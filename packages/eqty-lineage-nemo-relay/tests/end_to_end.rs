//! From Relay's event stream to a manifest on disk.
//!
//! Every other test here checks one piece. This drives the whole path the plugin actually takes:
//! deserialize the events Relay would hand a subscriber, attribute them to a session, classify them,
//! push them through the mailbox, and read back what landed on disk.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use eqty_lineage_nemo_relay::{
    LineageSession, MANIFEST_MARK, Mailbox, ManifestAnnounced, ManifestMark, Policy, Provider,
    Recorder, SessionFinished, SessionRouter, SignerFactory, classify, decode_event,
    session_factory,
};
use integrity::cid::blake3::blake3_cid_raw_binary;
use integrity::lineage::models::manifest::Manifest;
use integrity::lineage::models::statements::Statement;
use integrity::signer::{SignerType, ed25519_signer::Ed25519Signer};
use nemo_relay_plugin::Event;
use tempfile::TempDir;

fn signer_factory() -> SignerFactory {
    Box::new(|| {
        Ed25519Signer::create()
            .ok()
            .map(|signer| LineageSession::new(SignerType::ED25519(signer)))
    })
}

fn policy() -> Policy {
    Policy::new(vec![".env*".into(), "*.pem".into()], 1_048_576)
}

/// Replay events through the real path and return the directory they were written to.
///
/// The router is shared with the mailbox exactly as `register` shares it, so the scope-map pruning
/// at export is on the path these tests drive rather than a production-only branch.
fn replay(events: &[Event], into: &TempDir) -> Vec<ManifestMark> {
    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let announced: Arc<Mutex<Vec<ManifestMark>>> = Arc::new(Mutex::new(Vec::new()));
    let marks = Arc::clone(&announced);
    let mailbox = Mailbox::start(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        Box::new(move |mark: &ManifestMark| {
            marks.lock().expect("the marks lock").push(mark.clone())
        }),
    );

    for event in events {
        let Some(session_id) = router.lock().expect("the router lock").attribute(event) else {
            continue;
        };
        if let Some(lineage) = classify(event) {
            assert!(
                mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage),
                "the queue should not be full for a fixture this size"
            );
        }
    }

    // Dropping is the flush. On Codex it is the only export trigger there will ever be.
    // Dropped before the marks are read: the final export runs when the last handle goes.
    drop(mailbox);
    Arc::into_inner(announced)
        .expect("the mailbox thread has ended, so this is the only handle")
        .into_inner()
        .expect("the marks lock")
}

/// Make `path` impossible to write to, for any user.
///
/// A directory rather than a permission bit, because `just linux-check` runs the suite as root and a
/// read-only directory does not fail there at all -- the test would pass while proving nothing.
///
/// Retried because a checkpoint may be holding the very temporary file being claimed: the poll that
/// precedes this waits for the *first* checkpoint to land, and a fixture large enough to cross
/// `CHECKPOINT_EVERY` again can have another one in flight at exactly this moment. Taking the
/// `AlreadyExists` at face value would fail the test for a reason that has nothing to do with it.
fn block(path: &std::path::Path) {
    for _ in 0..500 {
        let _ = std::fs::remove_file(path);
        if std::fs::create_dir(path).is_ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("could not claim {} to make the write fail", path.display());
}

/// For tests about something other than the manifest mark. `replay` collects them instead.
fn ignore_marks() -> ManifestAnnounced {
    Box::new(|_mark: &ManifestMark| {})
}

/// The session-finished callback the plugin installs: prune the finished session's scopes.
fn forget_with(router: &Arc<Mutex<SessionRouter>>) -> SessionFinished {
    let router = Arc::clone(router);
    Box::new(move |session_id: &str| {
        router.lock().expect("the router lock").forget(session_id);
    })
}

/// The manifests a session wrote. One per session, and nothing beside it.
fn manifests(dir: &TempDir) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = written_json(dir);
    found.sort();
    found
}

fn written_json(dir: &TempDir) -> Vec<PathBuf> {
    fs::read_dir(dir.path())
        .expect("the manifest directory exists")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect()
}

fn fixture() -> Vec<Event> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex-session.jsonl");
    fs::read_to_string(path)
        .expect("fixture is readable")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| decode_event(line).expect("fixture line is an Event"))
        .collect()
}

#[test]
fn a_real_codex_session_writes_a_signed_manifest() {
    let into = TempDir::new().expect("a temp dir");
    replay(&fixture(), &into);

    let written = manifests(&into);
    assert_eq!(written.len(), 1, "one session, one manifest: {written:?}");

    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&written[0]).unwrap()).expect("the manifest is JSON");
    assert_eq!(manifest["version"], "3");
    assert!(
        manifest["statements"]
            .as_object()
            .is_some_and(|s| !s.is_empty()),
        "a manifest with no statements attests nothing"
    );
}

#[test]
fn the_manifest_is_named_for_its_session() {
    let into = TempDir::new().expect("a temp dir");
    replay(&fixture(), &into);

    let written = manifests(&into);
    let name = written[0]
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        name, "01a040aa-45b9-7562-a16b-37314dd082d7",
        "a manifest must be findable by the session it describes"
    );
}

#[test]
fn a_codex_session_of_shell_commands_yields_no_file_lineage() {
    // The plan predicted exactly this and it is the expected result, not a failure: that session ran
    // everything through `exec`, and a shell command that writes a file is not attributable from its
    // result. A manifest with no file provenance is still a real, signable manifest -- and the
    // coverage statement inside it is what tells a reader to read it that way.
    let into = TempDir::new().expect("a temp dir");
    replay(&fixture(), &into);

    let raw = fs::read_to_string(&manifests(&into)[0]).unwrap();
    assert!(
        !raw.contains("filePath"),
        "the Bash-only capture should produce no file nodes"
    );
}

/// A Claude Code tool scope, spelled the way Relay emits one.
///
/// Built rather than captured because the committed fixture is Codex, which never touches a file
/// through a structured tool. `Event` is `Deserialize`, and Relay deserializes these same bytes
/// before calling a subscriber, so this exercises the real decoding path.
fn claude_read(
    session: &str,
    uuid: &str,
    parent: &str,
    phase: &str,
    data: serde_json::Value,
) -> Event {
    serde_json::from_value(serde_json::json!({
        "atof_version": "0.1",
        "kind": "scope",
        "category": "tool",
        "scope_category": phase,
        "name": "Read",
        "uuid": uuid,
        "parent_uuid": parent,
        "timestamp": "2026-09-02T12:00:00.000000+00:00",
        "attributes": [],
        "data": data,
        "data_schema": null,
        "category_profile": { "tool_call_id": "toolu_01" },
        "metadata": {
            "session_id": session,
            "agent_kind": "claude-code",
            "harness": "claude-code",
            "hook_event_name": if phase == "start" { "PreToolUse" } else { "PostToolUse" },
            "source": "hook",
            "tool_correlation_status": "explicit"
        }
    }))
    .expect("a well-formed Relay event")
}

#[test]
fn a_claude_read_becomes_a_file_node_in_the_manifest() {
    let session = "01a040aa-0000-0000-0000-000000000001";
    let root = "01a040aa-0000-0000-0000-0000000000ff";
    let events = vec![
        claude_read(
            session,
            root,
            root,
            "start",
            serde_json::json!({ "file_path": "/report.md" }),
        ),
        claude_read(
            session,
            root,
            root,
            "end",
            serde_json::json!({
                "type": "text",
                "file": {
                    "filePath": "/report.md",
                    "content": "# Report\n\nFindings.\n",
                    "numLines": 3, "totalLines": 3, "startLine": 1
                }
            }),
        ),
    ];

    let into = TempDir::new().expect("a temp dir");
    replay(&events, &into);

    let raw = fs::read_to_string(&manifests(&into)[0]).unwrap();
    // Metadata is base64 inside the manifest, so assert on the decoded blobs.
    let manifest: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let decoded: String = manifest["blobs"]
        .as_object()
        .expect("a blobs map")
        .values()
        .filter_map(|blob| blob.as_str())
        .filter_map(|blob| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.decode(blob).ok()
        })
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .collect();

    assert!(
        decoded.contains("/report.md"),
        "the file the agent read should be a node"
    );
    assert!(
        decoded.contains("\"observed\":true"),
        "an explicit correlation must be recorded as observed, not inferred"
    );
}

#[test]
fn a_guessed_correlation_reaches_the_manifest_as_inferred() {
    // The correlation ladder only earns its keep if the bottom rung survives all the way into the
    // graph. `agent_fallback` means Relay had no hints pending and parented the call to the root
    // turn scope by default -- a guess. A reader who cannot tell that from direct evidence cannot
    // weigh the graph, so it must land as `observed: false`.
    let session = "01a040aa-0000-0000-0000-000000000003";
    let root = "01a040aa-0000-0000-0000-0000000000fd";
    let mut events = vec![
        claude_read(
            session,
            root,
            root,
            "start",
            serde_json::json!({ "file_path": "/guessed.md" }),
        ),
        claude_read(
            session,
            root,
            root,
            "end",
            serde_json::json!({
                "type": "text",
                "file": { "filePath": "/guessed.md", "content": "hi\n", "numLines": 1, "totalLines": 1, "startLine": 1 }
            }),
        ),
    ];
    for event in &mut events {
        let mut json = event.to_json_value();
        json["metadata"]["tool_correlation_status"] = serde_json::json!("agent_fallback");
        *event = serde_json::from_value(json).expect("still a well-formed event");
    }

    let into = TempDir::new().expect("a temp dir");
    replay(&events, &into);

    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifests(&into)[0]).unwrap()).unwrap();
    let decoded: String = manifest["blobs"]
        .as_object()
        .expect("a blobs map")
        .values()
        .filter_map(|blob| blob.as_str())
        .filter_map(|blob| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.decode(blob).ok()
        })
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .collect();

    assert!(
        decoded.contains("/guessed.md"),
        "the file should still be a node"
    );
    assert!(
        decoded.contains("\"observed\":false"),
        "a guessed correlation must not be recorded as an observation"
    );
    assert!(
        !decoded.contains("\"observed\":true"),
        "nothing in this capture was directly evidenced"
    );
}

#[test]
fn a_tool_whose_result_says_nothing_still_names_its_path() {
    // Relay passes tool arguments through verbatim, so a path is recoverable from the input even
    // when the result is a bare string. The node is identity-only -- this path was written, content
    // not established -- which is honest about what was seen and better than silence.
    let session = "01a040aa-0000-0000-0000-000000000002";
    let root = "01a040aa-0000-0000-0000-0000000000fe";
    let mut start = claude_read(
        session,
        root,
        root,
        "start",
        serde_json::json!({ "file_path": "/notes.md" }),
    );
    let mut end = claude_read(session, root, root, "end", serde_json::json!("ok"));
    // `claude_read` names the tool `Read`; rename both halves to a writing tool.
    for event in [&mut start, &mut end] {
        let mut json = event.to_json_value();
        json["name"] = serde_json::json!("Write");
        *event = serde_json::from_value(json).expect("still a well-formed event");
    }

    let into = TempDir::new().expect("a temp dir");
    replay(&[start, end], &into);

    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifests(&into)[0]).unwrap()).unwrap();
    let decoded: String = manifest["blobs"]
        .as_object()
        .expect("a blobs map")
        .values()
        .filter_map(|blob| blob.as_str())
        .filter_map(|blob| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.decode(blob).ok()
        })
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .collect();

    assert!(
        decoded.contains("/notes.md"),
        "the path from the arguments should be a node"
    );
    assert!(
        decoded.contains("unknown:/notes.md"),
        "and it must be marked as content never established, not as empty content"
    );
}

/// An LLM scope, spelled the way Relay emits one through its gateway.
///
/// Note what is *absent*: no `session_id` anywhere. Gateway events never carry one, so these are
/// attributed purely by walking `parent_uuid` up to a scope that does — which is the mechanism
/// `session.rs` exists for, exercised here end to end rather than in isolation.
fn llm_scope(
    name: &str,
    uuid: &str,
    parent: &str,
    phase: &str,
    profile: serde_json::Value,
) -> Event {
    serde_json::from_value(serde_json::json!({
        "atof_version": "0.1",
        "kind": "scope",
        "category": "llm",
        "scope_category": phase,
        "name": name,
        "uuid": uuid,
        "parent_uuid": parent,
        "timestamp": "2026-09-02T12:00:00.000000+00:00",
        "attributes": [],
        "data": null,
        "data_schema": null,
        "category_profile": profile,
        "metadata": { "gateway_path": "/v1/messages", "llm_correlation_status": "single_hint" }
    }))
    .expect("a well-formed Relay LLM event")
}

/// A turn scope, which is the hook-path event that names the session the LLM scopes hang from.
/// A turn scope as a host really sends one: the prompt, and the fields that say who opened it.
///
/// `source`, `agent_id` and `agent_kind` are the three the live ATOF streams showed varying --
/// `turn_source`, and the pair Codex adds when a turn belongs to an agent it spawned.
fn opened_turn(
    session: &str,
    uuid: &str,
    parent: &str,
    phase: &str,
    prompt: &str,
    source: &str,
    agent: Option<(&str, &str)>,
) -> Event {
    let mut metadata = serde_json::json!({
        "session_id": session,
        "agent_kind": "claude-code",
        "nemo_relay_scope_role": "turn",
        "turn_source": source,
    });
    if let Some((id, kind)) = agent {
        metadata["agent_id"] = serde_json::json!(id);
        metadata["agent_type"] = serde_json::json!(kind);
    }
    serde_json::from_value(serde_json::json!({
        "atof_version": "0.1",
        "kind": "scope",
        "category": "custom",
        "scope_category": phase,
        "name": "claude-code-turn",
        "uuid": uuid,
        "parent_uuid": parent,
        "timestamp": "2026-09-02T12:00:00.000000+00:00",
        "attributes": [],
        "data": { "prompt": prompt },
        "data_schema": null,
        "category_profile": null,
        "metadata": metadata
    }))
    .expect("a well-formed turn event")
}

fn turn_scope(session: &str, uuid: &str, parent: &str, phase: &str) -> Event {
    serde_json::from_value(serde_json::json!({
        "atof_version": "0.1",
        "kind": "scope",
        "category": "custom",
        "scope_category": phase,
        "name": "claude-code-turn",
        "uuid": uuid,
        "parent_uuid": parent,
        "timestamp": "2026-09-02T12:00:00.000000+00:00",
        "attributes": [],
        "data": null,
        "data_schema": null,
        "category_profile": null,
        "metadata": {
            "session_id": session,
            "agent_kind": "claude-code",
            "nemo_relay_scope_role": "turn"
        }
    }))
    .expect("a well-formed turn event")
}

/// Wait until the worker has written `how_many` manifests, rather than for a fixed duration.
///
/// A checkpoint happens on another thread. A sleep long enough on an idle laptop is a coin toss on a
/// CI runner building two other jobs beside it: `a_manifest_exists_before_the_session_ends` passed
/// here every time and failed there at 600ms. Polling asserts the same property without encoding an
/// assumption about how fast the machine is.
fn await_manifests(dir: &TempDir, how_many: usize) -> Vec<PathBuf> {
    for _ in 0..300 {
        let found = manifests(dir);
        if found.len() >= how_many {
            return found;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!(
        "expected {how_many} manifest(s) within 30s, found {:?}",
        manifests(dir)
    );
}

/// Every decoded blob that parses as a JSON object, for assertions about metadata *shape*.
///
/// Substring matching on the concatenated blobs cannot see shape: a nested value and the JSON
/// string encoding of that value differ only by escaping, which is exactly the difference the
/// explorer renders as `[object Object]`.
fn metadata_nodes(path: &std::path::Path) -> Vec<serde_json::Value> {
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    manifest["blobs"]
        .as_object()
        .expect("a blobs map")
        .values()
        .filter_map(|blob| blob.as_str())
        .filter_map(|blob| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.decode(blob).ok()
        })
        .filter_map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .filter(|value| value.is_object())
        .collect()
}

fn decoded_blobs(path: &std::path::Path) -> String {
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    manifest["blobs"]
        .as_object()
        .expect("a blobs map")
        .values()
        .filter_map(|blob| blob.as_str())
        .filter_map(|blob| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.decode(blob).ok()
        })
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .collect()
}

/// One turn containing one model call, with the given normalized conversation and reply.
///
/// Scope UUIDs are derived from `session` rather than fixed. Two sessions never share them in
/// reality, and a portability test whose two runs agreed on every identifier would pass for anything
/// derived from those identifiers -- which is a test that proves nothing.
fn one_model_call(
    session: &str,
    api: &str,
    messages: serde_json::Value,
    reply: &str,
) -> Vec<Event> {
    let tag = &session[session.len() - 2..];
    let root = format!("01a040aa-0000-0000-0000-00000000a{tag}0");
    let turn = format!("01a040aa-0000-0000-0000-00000000a{tag}1");
    let call = format!("01a040aa-0000-0000-0000-00000000a{tag}2");
    let (root, turn, call) = (root.as_str(), turn.as_str(), call.as_str());
    vec![
        turn_scope(session, turn, root, "start"),
        llm_scope(
            api,
            call,
            turn,
            "start",
            serde_json::json!({
                "model_name": "test-model",
                "annotated_request": { "messages": messages, "model": "test-model" }
            }),
        ),
        llm_scope(
            api,
            call,
            turn,
            "end",
            serde_json::json!({
                "model_name": "test-model",
                "annotated_response": {
                    "model": "test-model",
                    "message": reply,
                    // Relay's normalized vocabulary, not the provider's: Anthropic's `end_turn` and
                    // OpenAI's `stop` both arrive here as `complete`.
                    "finish_reason": "complete",
                    "usage": { "prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14 }
                }
            }),
        ),
    ]
}

#[test]
fn a_model_call_becomes_a_prompt_and_a_completion() {
    let into = TempDir::new().expect("a temp dir");
    replay(
        &one_model_call(
            "01a040aa-0000-0000-0000-00000000000a",
            "anthropic.messages",
            serde_json::json!([{ "role": "user", "content": "what is lineage?" }]),
            "provenance you can verify",
        ),
        &into,
    );

    let manifest = &manifests(&into)[0];
    let decoded = decoded_blobs(manifest);
    assert!(
        decoded.contains("what is lineage?"),
        "the prompt's bytes are in the document"
    );
    assert!(
        decoded.contains("provenance you can verify"),
        "and so are the completion's"
    );

    // As collection members rather than as nodes of their own. The node is the collection, which is
    // why the type is unchanged and the name is plural.
    let named: Vec<(String, String)> = metadata_nodes(manifest)
        .into_iter()
        .filter_map(|node| {
            Some((
                node["assetType"].as_str()?.to_string(),
                node["name"].as_str()?.to_string(),
            ))
        })
        .collect();
    for expected in [("Prompt", "prompts"), ("Reasoning", "completions")] {
        let expected = (expected.0.to_string(), expected.1.to_string());
        assert!(named.contains(&expected), "{expected:?} not in {named:?}");
    }

    // The finish reason and the usage ride on the call. They were always facts about the call
    // rather than about the bytes, and one collection cannot carry one of each per member.
    let call = metadata_nodes(manifest)
        .into_iter()
        .find(|node| node["computation_type"] == "model_call")
        .expect("the call's metadata");
    assert_eq!(
        call["finishReason"], "complete",
        "the finish reason travels with the call: {call}"
    );
    // Carried as a JSON string, not as a nested object -- see `encode_nested_values`. Parsed here
    // rather than substring-matched, so the assertion is about the value and not about escaping.
    let usage: serde_json::Value = serde_json::from_str(
        call["usage"]
            .as_str()
            .expect("usage is a JSON string, so the explorer can render it"),
    )
    .expect("and it parses back");
    assert_eq!(usage["total_tokens"], 14, "and so does the usage: {usage}");

    // Which member it used, so "the conversation behind this call" stays a question the document
    // answers once the payloads are inside a collection.
    assert_eq!(call["promptMember"], "0001", "{call}");
    assert_eq!(call["completionMember"], "0001", "{call}");
}
#[test]
fn the_same_conversation_through_two_providers_is_one_prompt() {
    // The claim that justifies reaching for `annotated_request` rather than the serialized `data`:
    // Relay normalizes the conversation, so the identical exchange through Anthropic Messages and
    // through OpenAI Responses hashes to the same prompt. Two sessions on different providers then
    // *join* on that node instead of forking on wire format.
    //
    // Hashing the raw provider JSON would fail this, and would fail it silently -- both manifests
    // would look perfectly well-formed while describing the same prompt as two different things.
    let messages = serde_json::json!([{ "role": "user", "content": "identical question" }]);

    let anthropic = TempDir::new().unwrap();
    replay(
        &one_model_call(
            "01a040aa-0000-0000-0000-00000000000b",
            "anthropic.messages",
            messages.clone(),
            "same",
        ),
        &anthropic,
    );
    let openai = TempDir::new().unwrap();
    replay(
        &one_model_call(
            "01a040aa-0000-0000-0000-00000000000c",
            "openai.responses",
            messages,
            "same",
        ),
        &openai,
    );

    let content_cid = |dir: &TempDir| -> String {
        let decoded = decoded_blobs(&manifests(dir)[0]);
        let marker = "\"assetType\":\"Prompt\"";
        let at = decoded
            .find(marker)
            .unwrap_or_else(|| panic!("no prompt node in {decoded}"));
        let tail = &decoded[at..];
        let key = "\"content-cid\":\"";
        let start = tail.find(key).expect("a prompt carries its content CID") + key.len();
        tail[start..].split('"').next().unwrap().to_string()
    };

    assert_eq!(
        content_cid(&anthropic),
        content_cid(&openai),
        "the same normalized conversation must be one prompt, whichever provider carried it"
    );
}

#[test]
fn a_response_without_its_request_is_not_half_recorded() {
    // A prompt is what makes a completion attributable. Recording output with no record of what was
    // asked would attest that the model said something, not that it was asked anything.
    let session = "01a040aa-0000-0000-0000-00000000000d";
    let root = "01a040aa-0000-0000-0000-0000000000ba";
    let turn = "01a040aa-0000-0000-0000-0000000000bb";
    let events = vec![
        turn_scope(session, turn, root, "start"),
        llm_scope(
            "anthropic.messages",
            "01a040aa-0000-0000-0000-0000000000bc",
            turn,
            "end",
            serde_json::json!({ "annotated_response": { "message": "orphan reply" } }),
        ),
    ];

    let into = TempDir::new().expect("a temp dir");
    replay(&events, &into);

    let decoded = decoded_blobs(&manifests(&into)[0]);
    assert!(
        !decoded.contains("orphan reply"),
        "a completion with no prompt must not become a node on its own"
    );
}

#[test]
fn a_repeated_response_records_the_call_once() {
    // Relay can deliver an end more than once -- a retried hook, a reconnect. The request is retired
    // when it is paired, so the second end finds nothing and is ignored. Without that, one exchange
    // would appear as two, and a reader counting model calls would be counting deliveries.
    let session = "01a040aa-0000-0000-0000-00000000000e";
    let mut events = one_model_call(
        session,
        "anthropic.messages",
        serde_json::json!([{ "role": "user", "content": "once" }]),
        "only once",
    );
    let repeated = events.last().expect("an end event").clone();
    events.push(repeated);

    let into = TempDir::new().expect("a temp dir");
    replay(&events, &into);

    let decoded = decoded_blobs(&manifests(&into)[0]);
    assert!(
        decoded.contains("\"ModelCall\":1"),
        "a repeated end must not double-count the exchange: {decoded}"
    );
}

#[test]
fn a_prompt_produces_a_completion_and_not_the_reverse() {
    // Direction is the whole content of a lineage edge. Reversed, the graph says the model's answer
    // produced the question -- which still parses, still verifies, and is backwards.
    let into = TempDir::new().expect("a temp dir");
    replay(
        &one_model_call(
            "01a040aa-0000-0000-0000-00000000000f",
            "anthropic.messages",
            serde_json::json!([{ "role": "user", "content": "the question" }]),
            "the answer",
        ),
        &into,
    );

    let path = &manifests(&into)[0];
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();

    // The collections the call was restated against -- the endpoints the document actually holds.
    let prompt = asset_urn_named(path, "prompts");
    let completion = asset_urn_named(path, "completions");

    let computation = manifest["statements"]
        .as_object()
        .expect("statements")
        .values()
        .find(|statement| statement["@type"] == "ComputationRegistration")
        .expect("the model call should be a computation");

    // `input` and `output` are each a single value or an array, so normalize before asserting.
    let cids = |field: &str| -> Vec<String> {
        match &computation[field] {
            serde_json::Value::String(one) => vec![one.clone()],
            serde_json::Value::Array(many) => many
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        }
    };
    let inputs = cids("input");
    let outputs = cids("output");

    assert!(
        inputs.contains(&prompt),
        "the prompts must be an input: inputs={inputs:?} prompt={prompt}"
    );
    assert_eq!(
        outputs,
        vec![completion],
        "the completions must be the sole output"
    );
    assert!(
        !outputs.contains(&prompt),
        "the prompt must never be an output -- that edge reads as the answer producing the question"
    );
}
#[test]
fn the_real_capture_records_its_model_calls() {
    // The reference Codex session made four model calls and touched no files through a structured
    // tool. Before this, its manifest had no computations at all.
    let into = TempDir::new().expect("a temp dir");
    replay(&fixture(), &into);

    let decoded = decoded_blobs(&manifests(&into)[0]);
    assert!(
        decoded.contains("\"assetType\":\"Prompt\""),
        "the capture's prompts should be nodes"
    );
    assert!(
        decoded.contains("\"ModelCall\":4"),
        "coverage should report four recorded model calls: {decoded}"
    );
}

/// A mark, which is how Relay carries session start, subagent lifecycle and compaction.
fn mark(session: &str, uuid: &str, parent: &str, name: &str, metadata: serde_json::Value) -> Event {
    let mut meta = serde_json::json!({ "session_id": session, "agent_kind": "claude-code" });
    if let (Some(target), Some(extra)) = (meta.as_object_mut(), metadata.as_object()) {
        for (key, value) in extra {
            target.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(serde_json::json!({
        "atof_version": "0.1",
        "kind": "mark",
        "name": name,
        "uuid": uuid,
        "parent_uuid": parent,
        "timestamp": "2026-09-02T12:00:00.000000+00:00",
        "metadata": meta
    }))
    .expect("a well-formed mark")
}

/// A whole session: agent, prompt, a model call, a tool call that reads and writes, a subagent, and
/// a compaction. Everything the plugin can currently record, in one run.
/// A session that opens, runs one tool, and never calls a model.
///
/// The case a view must decline: with no conversation there is nothing to drop, so writing one would
/// repeat the manifest under a second name.
fn only_a_tool(session: &str) -> Vec<Event> {
    let root = "01a040aa-0000-0000-0000-0000000000c0";
    let call = "01a040aa-0000-0000-0000-0000000000c1";
    vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        claude_read(
            session,
            call,
            root,
            "start",
            serde_json::json!({ "file_path": "/only.md" }),
        ),
        claude_read(
            session,
            call,
            root,
            "end",
            serde_json::json!({
                "type": "text",
                "file": {
                    "filePath": "/only.md", "content": "hi\n",
                    "numLines": 1, "totalLines": 1, "startLine": 1
                }
            }),
        ),
    ]
}

fn full_session(session: &str) -> Vec<Event> {
    let root = "01a040aa-0000-0000-0000-0000000000c0";
    let turn = "01a040aa-0000-0000-0000-0000000000c1";
    let call = "01a040aa-0000-0000-0000-0000000000c2";
    let tool = "01a040aa-0000-0000-0000-0000000000c3";

    let mut events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        turn_scope(session, turn, root, "start"),
    ];

    // The prompt that opened the turn.
    let mut prompt_event = turn_scope(session, turn, root, "start");
    let mut json = prompt_event.to_json_value();
    json["data"] = serde_json::json!({ "prompt": "summarise the report" });
    json["metadata"]["nemo_relay_scope_role"] = serde_json::json!("turn");
    prompt_event = serde_json::from_value(json).expect("a turn carrying a prompt");
    events.push(prompt_event);

    events.push(mark(session, "01a040aa-0000-0000-0000-0000000000c4", turn, "subagent",
        serde_json::json!({ "hook_event_name": "SubagentStart", "subagent_id": "sub-1", "agent_type": "researcher" })));

    events.push(llm_scope(
        "anthropic.messages",
        call,
        turn,
        "start",
        serde_json::json!({
            "model_name": "opus",
            "annotated_request": {
                "model": "opus",
                "instructions": "You are careful.",
                "messages": [{ "role": "user", "content": "summarise the report" }]
            }
        }),
    ));
    events.push(llm_scope(
        "anthropic.messages",
        call,
        turn,
        "end",
        serde_json::json!({
            "model_name": "opus",
            "annotated_response": {
                "model": "opus",
                "message": "Here is the summary.",
                "finish_reason": "complete",
                "usage": { "prompt_tokens": 12, "completion_tokens": 5, "total_tokens": 17 }
            }
        }),
    ));

    events.push(claude_read(
        session,
        tool,
        turn,
        "start",
        serde_json::json!({ "file_path": "/report.md" }),
    ));
    events.push(claude_read(
        session,
        tool,
        turn,
        "end",
        serde_json::json!({
            "filePath": "/report.md",
            "originalFile": "old body\n",
            "oldString": "old body",
            "newString": "new body",
            "replaceAll": false
        }),
    ));

    events.push(mark(
        session,
        "01a040aa-0000-0000-0000-0000000000c5",
        turn,
        "subagent",
        serde_json::json!({ "hook_event_name": "SubagentStop", "subagent_id": "sub-1" }),
    ));
    // Both halves, because Claude Code sends both. Sending only `PreCompact` is what let a single
    // compaction record as `compaction 1` and `compaction 2` without a test noticing.
    events.push(mark(
        session,
        "01a040aa-0000-0000-0000-0000000000c6",
        turn,
        "compact",
        serde_json::json!({ "hook_event_name": "PreCompact" }),
    ));
    events.push(mark(
        session,
        "01a040aa-0000-0000-0000-0000000000c7",
        turn,
        "compact",
        serde_json::json!({ "hook_event_name": "PostCompact" }),
    ));

    events
}

#[test]
fn a_full_session_produces_the_same_kind_of_manifest_as_the_shipped_integrations() {
    // The completeness bar, set by evidence rather than by opinion: the LangChain and DeepAgents
    // manifests in `manifests/` carry these asset types and these statement types, and a manifest
    // from this plugin should be recognisable as the same kind of document.
    let into = TempDir::new().expect("a temp dir");
    replay(&full_session("01a040aa-0000-0000-0000-000000000010"), &into);

    let path = &manifests(&into)[0];
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let decoded = decoded_blobs(path);

    for kind in [
        "Agent",
        "Model",
        "Prompt",
        "Reasoning",
        "System_Prompt",
        "Tool",
        "Document",
    ] {
        assert!(
            decoded.contains(&format!("\"assetType\":\"{kind}\"")),
            "a complete manifest should carry a {kind} node:\n{decoded}"
        );
    }

    let types: std::collections::BTreeSet<String> = manifest["statements"]
        .as_object()
        .expect("statements")
        .values()
        .filter_map(|statement| statement["@type"].as_str().map(str::to_string))
        .collect();
    for kind in [
        "DataRegistration",
        "MetadataRegistration",
        "ComputationRegistration",
        "CredentialRegistration",
    ] {
        assert!(types.contains(kind), "missing {kind}; present: {types:?}");
    }

    // Every asset is content-addressed. The shipped manifests contain no EntityRegistration at all,
    // and a node whose identity is a fresh UUID cannot join across runs.
    assert!(
        !types.contains("EntityRegistration"),
        "assets should be content-addressed, not minted: {types:?}"
    );

    assert!(
        decoded.contains("\"name\":") && decoded.contains("\"description\":"),
        "every asset should be named and described, as in the shipped manifests"
    );
}

#[test]
fn a_full_session_records_every_kind_of_activity_it_saw() {
    let into = TempDir::new().expect("a temp dir");
    replay(&full_session("01a040aa-0000-0000-0000-000000000011"), &into);
    let decoded = decoded_blobs(&manifests(&into)[0]);

    for (key, what) in [
        ("\"ModelCall\":1", "the model call"),
        // One, not two, though two hooks fired and two nodes exist.
        ("\"Compaction\":1", "the compaction"),
        ("pre-compaction 1", "the node for the moment before it"),
        ("post-compaction 1", "the node for the moment after it"),
        ("\"Activity\":1", "the tool run"),
        ("\"Agent\":2", "the agent and its subagent"),
        ("\"Tool\":1", "the tool it used"),
        ("\"Model\":1", "the model it called"),
    ] {
        assert!(
            decoded.contains(key),
            "coverage should report {what} ({key}):\n{decoded}"
        );
    }
}

#[test]
fn an_edit_links_the_version_read_to_the_version_written() {
    // The shape a file edit must have: the pre-image is an input and the post-image an output of the
    // same run, so the graph shows which version was changed into which.
    let into = TempDir::new().expect("a temp dir");
    replay(&full_session("01a040aa-0000-0000-0000-000000000012"), &into);
    let decoded = decoded_blobs(&manifests(&into)[0]);

    assert!(decoded.contains("\"fileVersion\":1"), "the version read");
    assert!(
        decoded.contains("\"fileVersion\":2"),
        "and the version written:\n{decoded}"
    );
}

/// Write both hosts' documents to `/tmp` for inspection by hand.
///
/// Both hosts, because the question "does this also work on Codex?" has been asked of every graph
/// change so far and the answer is never obvious from the code: the recorder is host-agnostic, but
/// what a host *emits* is not. Claude Code comes from a synthetic session, Codex from the committed
/// capture.
///
///     cargo test --test end_to_end dump_a_full_manifest -- --ignored
#[test]
#[ignore = "diagnostic: writes manifests to /tmp for inspection"]
fn dump_a_full_manifest() {
    let into = TempDir::new().expect("a temp dir");
    replay(&full_session("01a040aa-0000-0000-0000-000000000099"), &into);
    fs::copy(&manifests(&into)[0], "/tmp/relay-manifest.json").expect("copied");

    let codex = TempDir::new().expect("a temp dir");
    replay(&fixture(), &codex);
    fs::copy(&manifests(&codex)[0], "/tmp/codex-manifest.json").expect("copied");
}

/// Every computation's `computation_type` paired with its input CIDs.
///
/// The prompt rule differs by kind -- one model call, every tool call -- so a test that only counted
/// inputs could not tell the two apart, and the count alone would pass for the wrong reason.
fn computations_by_type(path: &std::path::Path) -> Vec<(String, Vec<String>)> {
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let statements = manifest["statements"].as_object().expect("statements");

    // `computation_type` lives on a metadata blob whose `subject` is the computation statement, so
    // the type is reached through that indirection rather than read off the statement.
    let decode = |metadata: &str| -> Option<String> {
        use base64::Engine as _;
        let bare = metadata.trim_start_matches("urn:cid:");
        let blob = manifest["blobs"][bare].as_str()?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(blob)
            .ok()?;
        let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        value["computation_type"].as_str().map(str::to_string)
    };

    statements
        .iter()
        .filter(|(_, statement)| statement["@type"] == "ComputationRegistration")
        .map(|(cid, statement)| {
            let kind = statements
                .values()
                .filter(|s| s["@type"] == "MetadataRegistration" && s["subject"] == cid.as_str())
                .filter_map(|s| s["metadata"].as_str())
                .find_map(decode)
                .unwrap_or_default();
            let inputs = match &statement["input"] {
                serde_json::Value::String(one) => vec![one.clone()],
                serde_json::Value::Array(many) => many
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            };
            (kind, inputs)
        })
        .collect()
}

/// Pull the input CIDs of every computation in a manifest.
fn computation_inputs(path: &std::path::Path) -> Vec<Vec<String>> {
    computation_edges(path, "input")
}

/// Every computation's `output` list, one entry per computation.
fn computation_outputs(path: &std::path::Path) -> Vec<Vec<String>> {
    computation_edges(path, "output")
}

fn computation_edges(path: &std::path::Path, side: &str) -> Vec<Vec<String>> {
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    manifest["statements"]
        .as_object()
        .expect("statements")
        .values()
        .filter(|statement| statement["@type"] == "ComputationRegistration")
        .map(|statement| match &statement[side] {
            serde_json::Value::String(one) => vec![one.clone()],
            serde_json::Value::Array(many) => many
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// Every blob in a manifest that parses as a JSON object.
///
/// Blobs are decoded one at a time rather than concatenated. A concatenated string cannot tell one
/// node's fields from the next one's, and both an actor's *descriptor* and its *metadata* are blobs
/// -- so a substring search for a name finds the descriptor, which carries no content CID.
fn blob_objects(path: &std::path::Path) -> Vec<serde_json::Value> {
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    manifest["blobs"]
        .as_object()
        .expect("a blobs map")
        .values()
        .filter_map(|blob| blob.as_str())
        .filter_map(|blob| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.decode(blob).ok()
        })
        .filter_map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .filter(|value| value.is_object())
        .collect()
}

/// The urn of the asset node with the given `name`.
///
/// Read off the `MetadataRegistration` that carries the node's metadata, because an identity-only
/// node is addressed on its descriptor rather than on the `content-cid` its metadata states.
fn asset_urn_named(path: &std::path::Path, name: &str) -> String {
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let blobs: std::collections::HashMap<String, serde_json::Value> = manifest["blobs"]
        .as_object()
        .expect("blobs")
        .iter()
        .filter_map(|(cid, blob)| {
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(blob.as_str()?)
                .ok()?;
            Some((
                format!("urn:cid:{cid}"),
                serde_json::from_slice(&bytes).ok()?,
            ))
        })
        .collect();
    manifest["statements"]
        .as_object()
        .expect("statements")
        .values()
        .filter(|statement| statement["@type"] == "MetadataRegistration")
        .find(|statement| {
            blobs
                .get(statement["metadata"].as_str().unwrap_or_default())
                .is_some_and(|metadata| metadata["name"] == name)
        })
        .and_then(|statement| statement["subject"].as_str().map(str::to_string))
        .unwrap_or_else(|| panic!("no asset node named {name}"))
}

/// The content CID of the asset node with the given `name`.
///
/// Keyed on name rather than on `assetType`, because several nodes share a type -- the user's
/// instruction and the conversation sent to the model are both `Prompt`.
fn cid_for_named(path: &std::path::Path, name: &str) -> String {
    blob_objects(path)
        .into_iter()
        .find(|object| object["name"] == name && object["content-cid"].is_string())
        .map(|object| object["content-cid"].as_str().unwrap().to_string())
        .unwrap_or_else(|| panic!("no asset node named {name}"))
}

#[test]
fn the_tool_is_an_input_to_the_run_it_performed() {
    // Registering a Tool node is not enough. If it is not wired into the computation, "which runs
    // used this tool" has no edge to follow and the node is decoration.
    let into = TempDir::new().expect("a temp dir");
    replay(&full_session("01a040aa-0000-0000-0000-000000000013"), &into);

    let path = &manifests(&into)[0];
    let tool = format!("urn:cid:{}", cid_for_named(path, "Read"));
    assert!(
        computation_inputs(path)
            .iter()
            .any(|inputs| inputs.contains(&tool)),
        "the Tool node should be an input to the run that used it"
    );
}

#[test]
fn a_removed_file_is_an_output_of_the_run_that_removed_it() {
    // A removal is something the run produced. As an input it would say the tool consumed the file
    // it deleted, and "what happened to this path" would have no edge to follow.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-0000000000f1";
    let root = "01a040aa-0000-0000-0000-0000000000f2";
    let call = "01a040aa-0000-0000-0000-0000000000f3";

    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        tool_scope(
            session,
            call,
            root,
            "start",
            "apply_patch",
            "toolu_d1",
            serde_json::json!({ "command": "*** Begin Patch\n*** Delete File: /app/gone.rs\n*** End Patch" }),
            None,
        ),
        tool_scope(
            session,
            call,
            root,
            "end",
            "apply_patch",
            "toolu_d1",
            serde_json::json!("ok"),
            None,
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    let removed = asset_urn_named(path, "/app/gone.rs");
    assert!(
        computation_outputs(path)
            .iter()
            .any(|outputs| outputs.contains(&removed)),
        "the removed file should be an output of the patch that removed it"
    );
    assert!(
        !computation_inputs(path)
            .iter()
            .any(|inputs| inputs.contains(&removed)),
        "and never an input"
    );
}

/// A session that calls the same tool twice and makes two model calls.
/// Two turns, each opening with its own instruction and making one model call.
///
/// `repeated_work` has one instruction and several calls, which pins "the first call only" but says
/// nothing about the *next* turn -- so a change that never reset the per-turn flag left every later
/// turn's call with no cause and no test noticed.
fn two_turns(session: &str) -> Vec<Event> {
    let root = "01a040aa-0000-0000-0000-0000000000f0";
    let mut events = Vec::new();
    for (index, ask) in [(1u8, "first instruction"), (2u8, "second instruction")] {
        let turn = format!("01a040aa-0000-0000-0000-0000000000f{index}");
        events.push(turn_scope(session, &turn, root, "start"));

        let mut prompt = turn_scope(session, &turn, root, "start");
        let mut json = prompt.to_json_value();
        json["data"] = serde_json::json!({ "prompt": ask });
        json["metadata"]["nemo_relay_scope_role"] = serde_json::json!("turn");
        prompt = serde_json::from_value(json).unwrap();
        events.push(prompt);

        let call = format!("01a040aa-0000-0000-0000-0000000000a{index}");
        events.push(llm_scope("anthropic.messages", &call, &turn, "start", serde_json::json!({
            "model_name": "opus",
            "annotated_request": { "model": "opus", "messages": [{ "role": "user", "content": ask }] }
        })));
        events.push(llm_scope("anthropic.messages", &call, &turn, "end", serde_json::json!({
            "model_name": "opus",
            "annotated_response": { "model": "opus", "message": ask, "finish_reason": "complete" }
        })));
    }
    events
}

fn repeated_work(session: &str) -> Vec<Event> {
    let root = "01a040aa-0000-0000-0000-0000000000d0";
    let turn = "01a040aa-0000-0000-0000-0000000000d1";
    let mut events = vec![turn_scope(session, turn, root, "start")];

    let mut prompt = turn_scope(session, turn, root, "start");
    let mut json = prompt.to_json_value();
    json["data"] = serde_json::json!({ "prompt": "do the thing" });
    json["metadata"]["nemo_relay_scope_role"] = serde_json::json!("turn");
    prompt = serde_json::from_value(json).unwrap();
    events.push(prompt);

    for (index, body) in [(2u8, "first"), (3u8, "second")] {
        let call = format!("01a040aa-0000-0000-0000-0000000000d{index}");
        events.push(llm_scope("anthropic.messages", &call, turn, "start", serde_json::json!({
            "model_name": "opus",
            "annotated_request": { "model": "opus", "messages": [{ "role": "user", "content": body }] }
        })));
        events.push(llm_scope("anthropic.messages", &call, turn, "end", serde_json::json!({
            "model_name": "opus",
            "annotated_response": { "model": "opus", "message": body, "finish_reason": "complete" }
        })));

        let tool = format!("01a040aa-0000-0000-0000-0000000000e{index}");
        events.push(claude_read(
            session,
            &tool,
            turn,
            "start",
            serde_json::json!({ "file_path": format!("/{body}.md") }),
        ));
        events.push(claude_read(
            session,
            &tool,
            turn,
            "end",
            serde_json::json!({
                "type": "text",
                "file": { "filePath": format!("/{body}.md"), "content": format!("{body}\n"),
                          "numLines": 1, "totalLines": 1, "startLine": 1 }
            }),
        ));
    }
    events
}

#[test]
fn a_tool_used_twice_is_one_node_with_two_edges() {
    // A tool called forty times must not be forty nodes. Deduplicating actors by identity is what
    // makes the graph answer "which runs used this" instead of listing forty lookalikes.
    let into = TempDir::new().expect("a temp dir");
    replay(
        &repeated_work("01a040aa-0000-0000-0000-000000000014"),
        &into,
    );
    let decoded = decoded_blobs(&manifests(&into)[0]);

    assert!(
        decoded.contains("\"Tool\":1"),
        "one Tool node for two calls:\n{decoded}"
    );
    assert!(
        decoded.contains("\"Model\":1"),
        "one Model node for two calls"
    );
    assert!(decoded.contains("\"Activity\":2"), "but two runs");
    assert!(decoded.contains("\"ModelCall\":2"), "and two model calls");
}

#[test]
fn the_user_prompt_feeds_the_call_it_caused_and_not_the_later_ones() {
    // The prompt caused the first call. The later ones were caused by what came back in between,
    // and repeating the prompt across all of them would assert the user asked several times.
    let into = TempDir::new().expect("a temp dir");
    replay(
        &repeated_work("01a040aa-0000-0000-0000-000000000015"),
        &into,
    );

    let path = &manifests(&into)[0];
    let prompt = format!("urn:cid:{}", cid_for_named(path, "user prompt"));
    let computations = computations_by_type(path);

    let model_calls: Vec<_> = computations
        .iter()
        .filter(|(kind, _)| kind == "model_call")
        .collect();
    let fed_model_calls = model_calls
        .iter()
        .filter(|(_, inputs)| inputs.contains(&prompt))
        .count();
    assert!(
        model_calls.len() > 1,
        "this fixture needs several model calls to be worth asserting on"
    );
    assert_eq!(
        fed_model_calls, 1,
        "the instruction caused the first call and not the later ones"
    );

    // Every tool call in the turn takes it, which is what keeps a prompt joined to the files it led
    // to once a view drops the conversation. A weaker claim than the model-call one on purpose: the
    // prompt is in the conversation behind every tool request in the turn.
    let tool_calls: Vec<_> = computations
        .iter()
        .filter(|(kind, _)| kind == "tool_call")
        .collect();
    assert!(!tool_calls.is_empty(), "the fixture runs tools");
    assert!(
        tool_calls
            .iter()
            .all(|(_, inputs)| inputs.contains(&prompt)),
        "every tool call in the turn serves the instruction: {tool_calls:#?}"
    );
}

#[test]
fn each_turn_is_caused_by_its_own_instruction() {
    // Every turn's first model call must name *that* turn's instruction. A per-turn flag that is set
    // and never reset gives the first turn a cause and leaves every later one with none -- which is
    // invisible in a one-turn fixture and survived a mutation until this existed.
    let into = TempDir::new().expect("a temp dir");
    replay(&two_turns("01a040aa-0000-0000-0000-0000000000f9"), &into);
    let path = &manifests(&into)[0];

    let prompts: Vec<String> = blob_objects(path)
        .into_iter()
        .filter(|object| object["name"] == "user prompt")
        .filter_map(|object| {
            object["content-cid"]
                .as_str()
                .map(|c| format!("urn:cid:{c}"))
        })
        .collect();
    assert_eq!(prompts.len(), 2, "two turns, two instructions: {prompts:?}");

    let model_calls: Vec<Vec<String>> = computations_by_type(path)
        .into_iter()
        .filter(|(kind, _)| kind == "model_call")
        .map(|(_, inputs)| inputs)
        .collect();
    assert_eq!(model_calls.len(), 2, "one call per turn");

    for prompt in &prompts {
        assert_eq!(
            model_calls
                .iter()
                .filter(|inputs| inputs.contains(prompt))
                .count(),
            1,
            "each instruction causes exactly one call: {prompt}"
        );
    }
}

#[test]
fn work_done_inside_a_subagent_is_credited_to_it() {
    // The point of tracking subagents. A manifest that credited everything to the root agent would
    // say one actor did work that several actors did, which is the thing a provenance record exists
    // to prevent.
    //
    // Attribution rides as metadata *on the activity*, not as one of its inputs -- an agent in
    // `inputs` would assert the activity consumed the agent, which is false. PROV keeps association
    // and usage apart.
    let into = TempDir::new().expect("a temp dir");
    replay(&full_session("01a040aa-0000-0000-0000-000000000016"), &into);
    let path = &manifests(&into)[0];

    let subagent = cid_for_named(path, "researcher");
    let root = cid_for_named(path, "claude-code");
    assert_ne!(subagent, root, "the subagent is its own node");

    let performers: Vec<String> = blob_objects(path)
        .into_iter()
        .filter_map(|object| object["performedBy"].as_str().map(str::to_string))
        .collect();
    assert!(
        !performers.is_empty(),
        "activities should say who performed them"
    );
    assert!(
        performers.iter().all(|who| who == &subagent),
        "the session's work happened inside the subagent, so it should be credited: {performers:?}"
    );

    // And the attribution must not be an input edge.
    let subagent_ref = format!("urn:cid:{subagent}");
    assert!(
        !computation_inputs(path)
            .iter()
            .any(|inputs| inputs.contains(&subagent_ref)),
        "an agent must never be an input -- that reads as the activity consuming the agent"
    );
}

#[test]
fn an_activity_says_what_kind_of_work_it_was() {
    let into = TempDir::new().expect("a temp dir");
    replay(&full_session("01a040aa-0000-0000-0000-000000000017"), &into);

    let kinds: std::collections::BTreeSet<String> = blob_objects(&manifests(&into)[0])
        .into_iter()
        .filter_map(|object| object["computation_type"].as_str().map(str::to_string))
        .collect();

    assert!(kinds.contains("model_call"), "got {kinds:?}");
    assert!(kinds.contains("tool_call"), "got {kinds:?}");
}

#[test]
fn every_statement_carries_a_credential() {
    // A metadata statement holds the claims a reader acts on -- a file's path, an activity's
    // `performedBy`. Without a credential over it, those claims are unattributed: the manifest
    // still verifies with them altered or added, so the attribution in the graph asserts nothing
    // about who made it. The shipped manifests credential every statement; this one did not,
    // and no existing check noticed, because "the manifest is internally sound" was only ever
    // asserted over the statements that happened to be signed.
    let into = TempDir::new().expect("a temp dir");
    replay(&full_session("01a040aa-0000-0000-0000-000000000098"), &into);

    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifests(&into)[0]).unwrap()).unwrap();
    let statements = manifest["statements"].as_object().expect("statements");

    let credentialed: std::collections::HashSet<&str> = statements
        .values()
        .filter(|s| s["@type"] == "CredentialRegistration")
        .filter_map(|s| s["credential"]["credentialSubject"]["id"].as_str())
        .collect();

    let uncredentialed: Vec<(&str, &str)> = statements
        .iter()
        .filter(|(_, s)| s["@type"] != "CredentialRegistration")
        .filter(|(id, _)| !credentialed.contains(id.as_str()))
        .map(|(id, s)| (s["@type"].as_str().unwrap_or("?"), id.as_str()))
        .collect();

    assert!(
        uncredentialed.is_empty(),
        "every statement should be attested, but these are not: {uncredentialed:?}"
    );
    assert!(
        statements
            .values()
            .any(|s| s["@type"] == "MetadataRegistration"),
        "the fixture must actually produce metadata statements, or this test proves nothing"
    );
}

#[test]
fn a_tool_run_records_what_it_was_invoked_with() {
    // Two live sessions recorded five tool runs each as `[Tool] -> Dataset`: something ran, here is
    // its output, and no record of what was asked of it. Most of the work went through Bash, so
    // most of the information was the command -- which the event carries and we were discarding.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000097";
    let tool = "01a040aa-0000-0000-0000-0000000000d1";
    let root = "01a040aa-0000-0000-0000-0000000000d0";

    let mut events = vec![mark(
        session,
        root,
        root,
        "session.start",
        serde_json::json!({ "model": "opus" }),
    )];
    events.push(claude_read(
        session,
        tool,
        root,
        "start",
        serde_json::json!({ "command": "curl -s https://example.com/weather" }),
    ));
    events.push(claude_read(
        session,
        tool,
        root,
        "end",
        serde_json::json!("18 degrees and raining"),
    ));
    replay(&events, &into);

    let path = &manifests(&into)[0];
    let decoded = decoded_blobs(path);
    assert!(
        decoded.contains("curl -s https://example.com/weather"),
        "the command the tool ran must be in the manifest:\n{decoded}"
    );

    // And it must be an *input* to the run -- the activity consumed it. Asserting only that the
    // bytes appear somewhere would pass with the node dangling off the graph.
    let arguments = format!("urn:cid:{}", cid_for_named(path, "Read input"));
    assert!(
        computation_inputs(path)
            .iter()
            .any(|inputs| inputs.contains(&arguments)),
        "the arguments must be an input to the run that used them"
    );
}

#[test]
fn a_second_export_never_overwrites_the_first() {
    // A session should end once. When it does not -- and a subagent scope end made that happen on a
    // real nine-turn session -- overwriting means the surviving file looks like a complete short
    // session instead of the tail of a truncated one. The turns that vanished were the only
    // evidence anything was wrong.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000096";
    replay(&full_session(session), &into);
    replay(&full_session(session), &into);

    let written = manifests(&into);
    assert_eq!(
        written.len(),
        2,
        "the second export must sit beside the first, not on top of it"
    );
    for path in &written {
        let bytes = fs::read(path).expect("each manifest is readable");
        assert!(!bytes.is_empty(), "neither manifest may be truncated");
    }
}

#[test]
fn a_manifest_exists_before_the_session_ends() {
    // The first completed unit of work checkpoints, so a crash or a kill leaves a partial recording
    // rather than nothing, and a manifest is visible while the agent is still working.
    let into = TempDir::new().expect("a temp dir");
    let events = full_session("01a040aa-0000-0000-0000-000000000095");
    // Everything except the events that close the session, so nothing triggers a final export.
    let mut mid = events;
    mid.truncate(6);

    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        ignore_marks(),
    );
    for event in &mid {
        let Some(session_id) = router.lock().expect("the router lock").attribute(event) else {
            continue;
        };
        if let Some(classified) = classify(event) {
            mailbox.send(&session_id, event.timestamp().to_rfc3339(), classified);
        }
    }

    // Waited for, not slept through, and the mailbox is deliberately not dropped -- dropping it
    // would flush and prove nothing about mid-session writes.
    let written = await_manifests(&into, 1);
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&written[0]).unwrap()).expect("checkpoint is valid JSON");
    assert!(
        !manifest["statements"].as_object().unwrap().is_empty(),
        "the checkpoint must carry the statements recorded so far"
    );
    assert!(
        decoded_blobs(&written[0]).contains("\"coverage\""),
        "a checkpoint states its coverage so far, since it may be the last write Relay allows"
    );
}

#[test]
fn two_subagents_of_one_kind_share_a_node_but_not_an_identity() {
    // Naming a subagent by its kind is what makes "what did a general-purpose agent do" answerable
    // across sessions -- but `record_actor` deduplicates by name, so parallel workers of the same
    // kind share the node. A live session fanned out to four identical subagents; without the
    // instance on each activity they become four indistinguishable performers.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000094";
    let root = "01a040aa-0000-0000-0000-000000000b00";
    let turn = "01a040aa-0000-0000-0000-000000000b01";

    let mut events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        turn_scope(session, turn, root, "start"),
    ];
    // Two subagents of the same kind, one after the other, each doing one tool call.
    for (index, uuid) in [
        "01a040aa-0000-0000-0000-000000000b10",
        "01a040aa-0000-0000-0000-000000000b20",
    ]
    .iter()
    .enumerate()
    {
        events.push(subagent_scope(
            session,
            uuid,
            turn,
            "start",
            "general-purpose",
        ));
        let tool = format!("01a040aa-0000-0000-0000-000000000c{index}0");
        events.push(claude_read(
            session,
            &tool,
            uuid,
            "start",
            serde_json::json!({ "file_path": format!("/work/{index}.md") }),
        ));
        events.push(claude_read(
            session,
            &tool,
            uuid,
            "end",
            serde_json::json!({ "file": { "filePath": format!("/work/{index}.md"),
                "content": format!("body {index}\n"), "numLines": 1, "startLine": 1,
                "totalLines": 1 }, "type": "text" }),
        ));
        events.push(subagent_scope(
            session,
            uuid,
            turn,
            "end",
            "general-purpose",
        ));
    }
    replay(&events, &into);

    let path = &manifests(&into)[0];
    let blobs: Vec<serde_json::Value> = blob_objects(path);
    let kinds = blobs
        .iter()
        .filter(|blob| blob["assetType"] == "Agent" && blob["name"] == "general-purpose")
        .count();
    assert_eq!(
        kinds, 1,
        "one kind of subagent is one node, however many ran"
    );
    let instances: std::collections::HashSet<String> = blobs
        .iter()
        .filter_map(|blob| blob.get("performedByInstance")?.as_str())
        .map(str::to_string)
        .collect();
    assert_eq!(
        instances.len(),
        2,
        "but the two instances stay distinguishable on the activities they performed: {instances:?}"
    );
}

/// A synthesized subagent scope, as Relay emits one: `agent` category, parented to the turn.
fn subagent_scope(session: &str, uuid: &str, parent: &str, phase: &str, kind: &str) -> Event {
    serde_json::from_value(serde_json::json!({
        "atof_version": "0.1",
        "kind": "scope",
        "uuid": uuid,
        "parent_uuid": parent,
        "name": format!("subagent:{uuid}"),
        "category": "agent",
        "scope_category": phase,
        "attributes": [],
        "timestamp": "2026-09-04T12:00:00Z",
        "metadata": {
            "session_id": session,
            "nemo_relay_scope_role": "subagent",
            "agent_type": kind
        }
    }))
    .expect("a subagent scope")
}

#[test]
fn a_tool_call_that_saw_no_files_says_so() {
    // Absence and silence look identical in a graph. A Codex session reads through `sed` and `awk`
    // because it has no read tool, so its manifest has no file nodes at all -- which reads exactly
    // like a session that touched nothing. The count is what separates the two.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000093";
    let root = "01a040aa-0000-0000-0000-000000000d00";
    let tool = "01a040aa-0000-0000-0000-000000000d01";

    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "gpt" }),
        ),
        claude_read(
            session,
            tool,
            root,
            "start",
            serde_json::json!({ "command": "awk 'END { print NR }' .env" }),
        ),
        claude_read(session, tool, root, "end", serde_json::json!("1")),
    ];
    replay(&events, &into);

    let decoded = decoded_blobs(&manifests(&into)[0]);
    assert!(
        decoded.contains("ToolCallWithoutFileObservation"),
        "a run that observed no files must record that it observed none:\n{decoded}"
    );
}

#[test]
fn a_session_with_no_agent_is_not_counted_as_one() {
    // Codex issues an ancillary model call to title the conversation, under a session id of its own.
    // One interactive session therefore produced two manifests: 432 statements of work, and 20
    // holding `{"title":"Create report.md"}`. Counting manifests to count sessions gets the wrong
    // answer, and the fragment attests a model call performed by nobody.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000092";

    // A model call and nothing else -- no `session.start`, so no agent is ever registered.
    let events = one_model_call(
        session,
        "openai.responses",
        serde_json::json!([{ "role": "user", "content": "title this conversation" }]),
        "{\"title\":\"Create report.md\"}",
    );
    replay(&events, &into);

    let written = manifests(&into);
    assert_eq!(written.len(), 1, "the call is still recorded, not dropped");
    let name = written[0]
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    assert!(
        name.ends_with(".unattributed.json"),
        "a manifest with no agent must say so in its name, got {name}"
    );
}

/// A tool scope with a chosen name, payload and terminal status.
///
/// `claude_read` fixes all three, which is why the gaps below went untested: every tool call in this
/// file used to arrive with both halves, a payload, and no stated outcome.
#[allow(clippy::too_many_arguments)]
fn tool_scope(
    session: &str,
    uuid: &str,
    parent: &str,
    phase: &str,
    name: &str,
    call_id: &str,
    data: serde_json::Value,
    status: Option<&str>,
) -> Event {
    let mut meta = serde_json::json!({
        "session_id": session,
        "agent_kind": "claude-code",
        "hook_event_name": if phase == "start" { "PreToolUse" } else { "PostToolUse" },
        "source": "hook",
        "tool_correlation_status": "explicit"
    });
    if let Some(status) = status {
        meta["status"] = serde_json::json!(status);
    }
    serde_json::from_value(serde_json::json!({
        "atof_version": "0.1",
        "kind": "scope",
        "category": "tool",
        "scope_category": phase,
        "name": name,
        "uuid": uuid,
        "parent_uuid": parent,
        "timestamp": "2026-09-02T12:00:00.000000+00:00",
        "attributes": [],
        "data": data,
        "data_schema": null,
        "category_profile": { "tool_call_id": call_id },
        "metadata": meta
    }))
    .expect("a well-formed tool scope")
}

/// Every tool-call activity in a manifest, as its metadata object.
fn tool_activities(path: &std::path::Path) -> Vec<serde_json::Value> {
    blob_objects(path)
        .into_iter()
        .filter(|blob| blob["computation_type"] == "tool_call")
        .collect()
}

#[test]
fn a_failed_tool_call_is_not_attested_as_ordinary_work() {
    // `is_error` was classified and then discarded: `ToolCallEnded` was destructured with `..` and
    // no field of the activity metadata carried it. So a call Relay had explicitly told us failed
    // was recorded identically to one that succeeded -- while the README claimed the opposite.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000f01";
    let root = "01a040aa-0000-0000-0000-000000000f02";
    let call = "01a040aa-0000-0000-0000-000000000f03";

    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        tool_scope(
            session,
            call,
            root,
            "start",
            "Bash",
            "toolu_f1",
            serde_json::json!({ "command": "false" }),
            None,
        ),
        tool_scope(
            session,
            call,
            root,
            "end",
            "Bash",
            "toolu_f1",
            serde_json::json!("exit status 1\n"),
            Some("error"),
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    let activities = tool_activities(path);
    let outcomes: Vec<&str> = activities
        .iter()
        .filter_map(|activity| activity["outcome"].as_str())
        .collect();
    assert_eq!(
        outcomes,
        vec!["failed"],
        "the activity must say the call failed"
    );
    assert!(
        decoded_blobs(path).contains("\"ToolCallFailed\":1"),
        "and coverage must count it:\n{}",
        decoded_blobs(path)
    );
}

#[test]
fn a_tool_call_of_unknown_outcome_is_not_rounded_to_success() {
    // The guard on the test above. Codex states no terminal status at all, so `None` is the common
    // case; recording it as `succeeded` would attest a clean run over one whose failures were simply
    // invisible. `null` and the separate counter are the honest record.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000f11";
    let root = "01a040aa-0000-0000-0000-000000000f12";
    let call = "01a040aa-0000-0000-0000-000000000f13";

    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "gpt" }),
        ),
        tool_scope(
            session,
            call,
            root,
            "start",
            "Bash",
            "toolu_f2",
            serde_json::json!({ "command": "ls" }),
            None,
        ),
        tool_scope(
            session,
            call,
            root,
            "end",
            "Bash",
            "toolu_f2",
            serde_json::json!("a.txt\n"),
            None,
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    for activity in tool_activities(path) {
        assert!(
            activity["outcome"].is_null(),
            "an unstated outcome stays unstated: {activity}"
        );
    }
    assert!(
        decoded_blobs(path).contains("\"ToolCallOutcomeUnknown\":1"),
        "coverage must separate 'we did not see' from 'it succeeded'"
    );
}

#[test]
fn a_tool_end_without_its_start_is_still_recorded() {
    // Relay synthesizes ids for post-only hooks, and an end whose id matches no stored start left
    // `open` empty -- which dropped the Tool actor, the arguments and the result together. For a
    // read that was worse than losing the run: with no outputs the activity was refused outright,
    // leaving the file node in the graph with nothing to say which run produced it.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000f21";
    let root = "01a040aa-0000-0000-0000-000000000f22";

    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        // No start half at all.
        tool_scope(
            session,
            "01a040aa-0000-0000-0000-000000000f23",
            root,
            "end",
            "Read",
            "toolu_orphan",
            serde_json::json!({ "file": { "filePath": "/work/only.md", "content": "hi\n",
                "numLines": 1, "startLine": 1, "totalLines": 1 }, "type": "text" }),
            None,
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    let activities = tool_activities(path);
    assert_eq!(
        activities.len(),
        1,
        "the end event names the tool, so the run is recordable: {activities:?}"
    );
    assert_eq!(activities[0]["tool"], "Read");
    let blobs = blob_objects(path);
    assert!(
        blobs
            .iter()
            .any(|blob| blob["assetType"] == "Tool" && blob["name"] == "Read"),
        "and the Tool actor is registered from that name"
    );
    assert!(
        blobs
            .iter()
            .any(|blob| blob["assetType"] == "Document" && blob["filePath"] == "/work/only.md"),
        "with the file it read reachable from the run"
    );
}

#[test]
fn a_tool_end_carrying_no_payload_is_counted_rather_than_dropped() {
    // The early return on a missing result also skipped the coverage note, so such a call was
    // invisible in the graph *and* absent from the counts -- the one combination a reader cannot
    // detect. The arguments still name the tool and, often, a path.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000f31";
    let root = "01a040aa-0000-0000-0000-000000000f32";
    let call = "01a040aa-0000-0000-0000-000000000f33";

    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        tool_scope(
            session,
            call,
            root,
            "start",
            "Write",
            "toolu_f4",
            serde_json::json!({ "file_path": "/work/silent.md", "content": "x\n" }),
            None,
        ),
        tool_scope(
            session,
            call,
            root,
            "end",
            "Write",
            "toolu_f4",
            serde_json::Value::Null,
            None,
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    let decoded = decoded_blobs(path);
    assert!(
        decoded.contains("\"ToolCallWithoutResult\":1"),
        "the missing payload is stated:\n{decoded}"
    );
    assert!(
        blob_objects(path)
            .iter()
            .any(|blob| blob["filePath"] == "/work/silent.md"),
        "and the path from the arguments still reaches the graph"
    );
}

#[test]
fn a_sibling_subagent_keeps_its_attribution_when_another_finishes() {
    // The mis-attribution this whole mechanism exists to prevent, arriving through the mechanism
    // itself. `SubagentEnded` ignored its own id and cleared the single active slot, so the *first*
    // stop in a fan-out un-attributed every sibling still running: their later calls were credited
    // to the root agent with no instance. A live session fanned out to four workers at once, and the
    // existing test passed only because it ran its two subagents strictly one after the other.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000f41";
    let root = "01a040aa-0000-0000-0000-000000000f42";
    let turn = "01a040aa-0000-0000-0000-000000000f43";
    let first = "01a040aa-0000-0000-0000-000000000f44";
    let second = "01a040aa-0000-0000-0000-000000000f45";

    let read = |uuid: &str, parent: &str, phase: &str, path: &str| {
        tool_scope(
            session,
            uuid,
            parent,
            phase,
            "Read",
            uuid,
            if phase == "start" {
                serde_json::json!({ "file_path": path })
            } else {
                serde_json::json!({ "file": { "filePath": path, "content": "body\n",
                    "numLines": 1, "startLine": 1, "totalLines": 1 }, "type": "text" })
            },
            None,
        )
    };

    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        turn_scope(session, turn, root, "start"),
        // Both start before either finishes: a genuine fan-out.
        subagent_scope(session, first, turn, "start", "Explore"),
        subagent_scope(session, second, turn, "start", "Plan"),
        // The first one finishes. The second is still working.
        subagent_scope(session, first, turn, "end", "Explore"),
        read(
            "01a040aa-0000-0000-0000-000000000f46",
            second,
            "start",
            "/work/after.md",
        ),
        read(
            "01a040aa-0000-0000-0000-000000000f46",
            second,
            "end",
            "/work/after.md",
        ),
        subagent_scope(session, second, turn, "end", "Plan"),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    let activities = tool_activities(path);
    assert_eq!(activities.len(), 1, "one tool call: {activities:?}");
    assert_eq!(
        activities[0]["performedByInstance"], second,
        "work after a sibling stopped still belongs to the subagent that did it: {}",
        activities[0]
    );
    assert_eq!(activities[0]["attribution"], "sole-live-subagent");

    // And the performer is the surviving subagent's node, not the root agent's.
    let plan = blob_objects(path)
        .into_iter()
        .find(|blob| blob["assetType"] == "Agent" && blob["name"] == "Plan")
        .expect("the second subagent is a node");
    assert_eq!(
        activities[0]["performedBy"], plan["content-cid"],
        "credited to the subagent, not the session root"
    );
}

#[test]
fn work_done_while_several_subagents_run_says_it_cannot_tell_which() {
    // Relay reports that *a* subagent is running, never which one performed a given call. With
    // siblings in flight the performer is genuinely unknown, so the run is filed under the root
    // agent and marked -- a specific wrong attribution would be worse, because a reader would act on
    // it. `performedBy` alone cannot express this, which is what `attribution` is for.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000f51";
    let root = "01a040aa-0000-0000-0000-000000000f52";
    let turn = "01a040aa-0000-0000-0000-000000000f53";
    let call = "01a040aa-0000-0000-0000-000000000f56";

    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        turn_scope(session, turn, root, "start"),
        subagent_scope(
            session,
            "01a040aa-0000-0000-0000-000000000f54",
            turn,
            "start",
            "Explore",
        ),
        subagent_scope(
            session,
            "01a040aa-0000-0000-0000-000000000f55",
            turn,
            "start",
            "Explore",
        ),
        tool_scope(
            session,
            call,
            turn,
            "start",
            "Read",
            "toolu_f5",
            serde_json::json!({ "file_path": "/work/both.md" }),
            None,
        ),
        tool_scope(
            session,
            call,
            turn,
            "end",
            "Read",
            "toolu_f5",
            serde_json::json!({ "file": { "filePath": "/work/both.md", "content": "b\n",
                "numLines": 1, "startLine": 1, "totalLines": 1 }, "type": "text" }),
            None,
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    let activities = tool_activities(path);
    assert_eq!(activities.len(), 1);
    assert_eq!(
        activities[0]["attribution"], "ambiguous-parallel-subagents",
        "the uncertainty is stated rather than resolved by guessing: {}",
        activities[0]
    );
    assert!(
        activities[0]["performedByInstance"].is_null(),
        "and no instance is claimed"
    );
    assert!(
        decoded_blobs(path).contains("\"AmbiguousSubagentAttribution\":1"),
        "coverage counts it, so it is visible without walking every activity"
    );
}

#[test]
fn a_loss_is_charged_even_before_its_session_opens() {
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000f62";
    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        ignore_marks(),
    );

    // The first event of a session is the one whose loss matters most, and nothing has opened the
    // session yet when it is lost.
    mailbox.note_dropped(session);
    // Enough never-opened sessions to force the stale counts to be shed.
    for stale in 0..2000 {
        mailbox.note_dropped(&format!("never-opened-{stale}"));
    }
    for event in &full_session(session) {
        let Some(session_id) = router.lock().expect("the router lock").attribute(event) else {
            continue;
        };
        if let Some(lineage) = classify(event) {
            mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage);
        }
    }
    mailbox.note_dropped(session);
    drop(mailbox);

    let written = manifests(&into);
    assert_eq!(written.len(), 1, "a loss alone does not open a session");
    let decoded = decoded_blobs(&written[0]);
    assert!(
        decoded.contains("\"EventsDropped\":2"),
        "shedding stale counts must keep the open session's:\n{decoded}"
    );
}

#[test]
fn a_manifest_states_whether_events_were_dropped() {
    // `dropped_events` was initialized, never incremented, and explicitly discarded (`let _ =
    // dropped`), while the queue's own doc comment promised the manifest would state the loss. A
    // recording with holes that does not say so reads exactly like a complete one.
    let into = TempDir::new().expect("a temp dir");
    replay(&full_session("01a040aa-0000-0000-0000-000000000f61"), &into);

    let decoded = decoded_blobs(&manifests(&into)[0]);
    assert!(
        decoded.contains("\"EventsDropped\":0"),
        "stated even at zero: a reader asking whether the graph is complete should not have to \
         know that absence means none:\n{decoded}"
    );
}

#[test]
fn a_finished_session_stops_being_tracked() {
    // `SessionRouter::forget` existed, was documented as "called at export", and was called from
    // nowhere but its own test. `attribute` inserts an entry for *every* event -- including the
    // `llm.chunk` marks that are 428 of 445 events in the reference capture -- so a long-lived
    // gateway accumulated scopes for every session it ever saw.
    let into = TempDir::new().expect("a temp dir");
    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        ignore_marks(),
    );

    let events = full_session("01a040aa-0000-0000-0000-000000000f71");
    for event in &events {
        let Some(session_id) = router.lock().expect("the router lock").attribute(event) else {
            continue;
        };
        if let Some(classified) = classify(event) {
            mailbox.send(&session_id, event.timestamp().to_rfc3339(), classified);
        }
    }
    assert!(
        router.lock().expect("the router lock").tracked_scopes() > 0,
        "the session's scopes are tracked while it runs"
    );

    // Dropping the mailbox exports every open session, which is what reports them finished.
    drop(mailbox);
    assert_eq!(
        router.lock().expect("the router lock").tracked_scopes(),
        0,
        "and released once its manifest is written"
    );
}

/// A turn scope carrying the user's instruction, which is where `PromptSubmitted` comes from.
fn turn_with_prompt(session: &str, uuid: &str, parent: &str, text: &str) -> Event {
    serde_json::from_value(serde_json::json!({
        "atof_version": "0.1",
        "kind": "scope",
        "category": "custom",
        "scope_category": "start",
        "name": "claude-code-turn",
        "uuid": uuid,
        "parent_uuid": parent,
        "timestamp": "2026-09-02T12:00:00.000000+00:00",
        "attributes": [],
        "data": { "prompt": text },
        "data_schema": null,
        "category_profile": null,
        "metadata": {
            "session_id": session,
            "agent_kind": "claude-code",
            "nemo_relay_scope_role": "turn"
        }
    }))
    .expect("a turn scope carrying a prompt")
}

#[test]
fn a_call_that_was_never_recorded_does_not_consume_the_turn_prompt() {
    // The prompt was taken with `Option::take` before the call was known to be recordable, and
    // `record_model_call` bails after registering its inputs when no response arrived. So a first
    // call that ended without a reply spent the prompt on an activity that was never written: the
    // prompt node was left orphaned, and the next call in the same turn -- the one that did produce
    // an answer -- had nothing to say what it had been asked.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000f81";
    let root = "01a040aa-0000-0000-0000-000000000f82";
    let turn = "01a040aa-0000-0000-0000-000000000f83";
    let dropped = "01a040aa-0000-0000-0000-000000000f84";
    let answered = "01a040aa-0000-0000-0000-000000000f85";

    let request = serde_json::json!({
        "model_name": "test-model",
        "annotated_request": {
            "messages": [{ "role": "user", "content": "go" }],
            "model": "test-model"
        }
    });

    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "test-model" }),
        ),
        turn_with_prompt(session, turn, root, "summarize the report"),
        // A call that ends with no response at all. Nothing is recorded for it.
        llm_scope(
            "anthropic.messages",
            dropped,
            turn,
            "start",
            request.clone(),
        ),
        llm_scope(
            "anthropic.messages",
            dropped,
            turn,
            "end",
            serde_json::json!({ "model_name": "test-model" }),
        ),
        // The next call in the same turn does answer, and it is the one the prompt caused.
        llm_scope("anthropic.messages", answered, turn, "start", request),
        llm_scope(
            "anthropic.messages",
            answered,
            turn,
            "end",
            serde_json::json!({
                "model_name": "test-model",
                "annotated_response": {
                    "model": "test-model",
                    "message": "here it is",
                    "finish_reason": "complete"
                }
            }),
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    let decoded = decoded_blobs(path);
    assert!(
        decoded.contains("\"ModelCallWithoutResponse\":1"),
        "the first call is still counted as unrecorded:\n{decoded}"
    );
    assert!(
        decoded.contains("\"ModelCall\":1"),
        "and the second is recorded"
    );

    let prompt = format!("urn:cid:{}", cid_for_named(path, "user prompt"));
    let feeding = computation_inputs(path)
        .iter()
        .filter(|inputs| inputs.contains(&prompt))
        .count();
    assert_eq!(
        feeding, 1,
        "the instruction must reach the call that answered it, not be spent on the one that did not"
    );
}

#[test]
fn an_event_that_completes_nothing_writes_no_manifest() {
    // A snapshot copies the entire recording, so checkpointing per event rewrites the whole manifest
    // hundreds of times -- and a manifest written between a tool's start and its end holds the
    // arguments of a call whose result is still coming. Only a completed unit of work is worth it.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000f91";
    let root = "01a040aa-0000-0000-0000-000000000f92";
    let call = "01a040aa-0000-0000-0000-000000000f93";

    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        ignore_marks(),
    );

    // A session start and a tool call that has not come back yet. Neither completes anything.
    for event in [
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        tool_scope(
            session,
            call,
            root,
            "start",
            "Read",
            "toolu_f9",
            serde_json::json!({ "file_path": "/work/pending.md" }),
            None,
        ),
    ] {
        let Some(session_id) = router.lock().expect("the router lock").attribute(&event) else {
            continue;
        };
        if let Some(classified) = classify(&event) {
            mailbox.send(&session_id, event.timestamp().to_rfc3339(), classified);
        }
    }
    // Absence is the one thing polling cannot establish: "no manifest yet" and "the worker has not
    // started" look identical, and on a loaded machine a bare sleep really does mean the second. So
    // the absence is paired with a positive control below -- if the worker were merely slow, that
    // control would fail too, and it is what makes this half mean anything.
    std::thread::sleep(std::time::Duration::from_millis(600));
    assert!(
        manifests(&into).is_empty(),
        "nothing has completed, so nothing is worth rewriting the manifest for: {:?}",
        manifests(&into)
    );

    // The control: complete the call. Now a checkpoint is warranted, and the worker writes one.
    let end = tool_scope(
        session,
        call,
        root,
        "end",
        "Read",
        "toolu_f9",
        serde_json::json!({ "file": { "filePath": "/work/pending.md", "content": "done\n",
            "numLines": 1, "startLine": 1, "totalLines": 1 }, "type": "text" }),
        None,
    );
    let session_id = router
        .lock()
        .expect("the router lock")
        .attribute(&end)
        .expect("the tool end attributes to the session");
    mailbox.send(
        &session_id,
        end.timestamp().to_rfc3339(),
        classify(&end).expect("a tool end classifies"),
    );
    let written = await_manifests(&into, 1);
    let checkpoint = fs::read(&written[0]).expect("the checkpoint");

    // Nothing happened since, so shutdown leaves the file as it is: Relay 1.0 allows it seconds.
    drop(mailbox);
    let final_manifests = manifests(&into);
    assert_eq!(
        final_manifests.len(),
        1,
        "one session is one manifest: {final_manifests:?}"
    );
    assert_eq!(fs::read(&final_manifests[0]).unwrap(), checkpoint);
    assert!(
        decoded_blobs(&final_manifests[0]).contains("\"coverage\""),
        "the finished recording states its coverage"
    );
}

// ------------------------------------------------------- the sealed conversation

#[test]
fn one_document_is_written_and_announced_under_one_name() {
    // A session writes its manifest and nothing beside it. The conversation it would have held is
    // sealed into a collection per type, so there is no second document for a consumer to fetch and
    // no second mark name to subscribe to.
    let into = TempDir::new().unwrap();
    let marks = replay(&full_session("01a040aa-0000-0000-0000-000000000fc5"), &into);

    let written = manifests(&into);
    assert_eq!(written.len(), 1, "one session, one document: {written:?}");
    assert_eq!(marks.len(), 1, "announced once: {marks:#?}");

    let announced = &marks[0];
    assert_eq!(
        MANIFEST_MARK, "eqty.manifest",
        "one document, one mark name"
    );
    assert_eq!(&announced.path, &written[0]);
    assert_eq!(
        announced.cid,
        blake3_cid_raw_binary(&fs::read(&written[0]).unwrap()).unwrap(),
        "the announced CID is over the bytes that were written"
    );
}
#[test]
fn the_document_drops_the_conversation_and_keeps_what_happened() {
    let into = TempDir::new().unwrap();
    replay(&full_session("01a040aa-0000-0000-0000-000000000fc6"), &into);
    let path = &manifests(&into)[0];

    let named: Vec<(String, String)> = blob_objects(path)
        .into_iter()
        .filter_map(|node| {
            Some((
                node["assetType"].as_str()?.to_string(),
                node["name"].as_str()?.to_string(),
            ))
        })
        .collect();

    for gone in [
        ("Prompt", "prompt"),
        ("Reasoning", "completion"),
        ("System_Prompt", "system prompt"),
    ] {
        let gone = (gone.0.to_string(), gone.1.to_string());
        assert!(
            !named.contains(&gone),
            "the conversation is not nodes: {gone:?}"
        );
    }
    for sealed in [
        ("Prompt", "prompts"),
        ("Reasoning", "completions"),
        ("System_Prompt", "system prompts"),
    ] {
        let sealed = (sealed.0.to_string(), sealed.1.to_string());
        assert!(named.contains(&sealed), "it is a collection: {sealed:?}");
    }

    // The instruction is not the monologue, and it shares `Prompt` with the conversation -- which is
    // why the rule is keyed on the name as well as the type.
    //
    // Asserted against the document's `DataRegistration`s rather than its surviving blobs: a kept
    // tool call still names the instruction in its inputs, so the blob is retained either way and a
    // blob-level check passes even when the node was dropped.
    let registered = registered_nodes(path);
    let instruction = blob_objects(path)
        .into_iter()
        .find(|node| node["name"] == "user prompt")
        .and_then(|node| node["content-cid"].as_str().map(str::to_string))
        .expect("the fixture submits an instruction");
    assert!(
        registered.contains(&instruction),
        "the human's instruction is still a node, not just a retained blob"
    );
    assert!(
        named.iter().any(|(kind, _)| kind == "Tool"),
        "and so do the tools that ran"
    );
}
#[test]
fn a_session_with_no_conversation_keeps_the_manifest_as_it_is() {
    // No model calls, so nothing to seal and nothing to reduce. Projecting anyway would rewrite the
    // document into a copy of itself under a shape that claims a reduction happened.
    let into = TempDir::new().unwrap();
    // A tool call and no model call: `only_a_tool` opens a session and runs one `Write`.
    let marks = replay(&only_a_tool("01a040aa-0000-0000-0000-000000000fc7"), &into);

    assert_eq!(marks.len(), 1, "one document is announced: {marks:#?}");
}
#[test]
fn the_reduced_document_still_verifies_as_a_manifest() {
    // The point of a subset rather than a re-recording: every kept statement carries its original
    // CID and its original credential, so what ships is an attestation and not a summary of one.
    let into = TempDir::new().unwrap();
    replay(&full_session("01a040aa-0000-0000-0000-000000000fc9"), &into);
    let view = &manifests(&into)[0];
    let parsed: Manifest = serde_json::from_slice(&fs::read(view).unwrap())
        .expect("the view round-trips through Manifest");
    assert!(
        parsed
            .statements
            .values()
            .any(|statement| matches!(statement, Statement::CredentialRegistration(_))),
        "the credentials that sign it come along"
    );

    // Every CID a kept statement references resolves, in blobs or in contexts -- the §11 property
    // that makes a manifest internally sound, asserted on the reduced one too.
    let raw: serde_json::Value = serde_json::from_slice(&fs::read(view).unwrap()).unwrap();
    let blobs = raw["blobs"].as_object().unwrap();
    let contexts = raw["contexts"].as_object().unwrap();
    let statements = raw["statements"].as_object().unwrap();
    let mut missing: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    collect(&raw["statements"], &mut seen);
    for cid in seen {
        let bare = cid.trim_start_matches("urn:cid:").to_string();
        let known = blobs.contains_key(&bare)
            || contexts
                .keys()
                .any(|key| key.trim_start_matches("urn:cid:") == bare)
            || statements
                .keys()
                .any(|key| key.trim_start_matches("urn:cid:") == bare);
        if !known {
            missing.push(bare);
        }
    }
    assert!(missing.is_empty(), "unresolved references: {missing:?}");

    // Stronger than "the CID resolves somewhere": an activity's inputs and outputs must be
    // *registered* in the view. A blob can survive because some kept statement mentions its CID
    // while the `DataRegistration` for it was dropped -- an edge to a node the document does not
    // contain, which reads as a complete graph and is not one.
    let registered = registered_nodes(view);
    let mut unregistered: Vec<String> = Vec::new();
    for statement in statements.values() {
        if statement["@type"] != "ComputationRegistration" {
            continue;
        }
        for field in ["input", "output"] {
            let mut edges: Vec<String> = Vec::new();
            collect(&statement[field], &mut edges);
            for cid in edges {
                let bare = cid.trim_start_matches("urn:cid:").to_string();
                if !registered.contains(&bare) {
                    unregistered.push(bare);
                }
            }
        }
    }
    assert!(
        unregistered.is_empty(),
        "activities reference nodes the view did not register: {unregistered:?}"
    );
}

/// The bare CIDs the view registers as data -- the nodes it actually contains.
fn registered_nodes(path: &std::path::Path) -> std::collections::HashSet<String> {
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let mut found = std::collections::HashSet::new();
    for statement in manifest["statements"].as_object().unwrap().values() {
        if statement["@type"] != "DataRegistration" {
            continue;
        }
        let mut cids: Vec<String> = Vec::new();
        collect(&statement["data"], &mut cids);
        for cid in cids {
            found.insert(cid.trim_start_matches("urn:cid:").to_string());
        }
    }
    found
}

/// Every CID-shaped string inside a JSON value.
fn collect(value: &serde_json::Value, found: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text)
            if text.starts_with("urn:cid:")
                || text.starts_with("baf")
                || text.starts_with("bag") =>
        {
            found.push(text.clone())
        }
        serde_json::Value::Object(fields) => fields.values().for_each(|v| collect(v, found)),
        serde_json::Value::Array(items) => items.iter().for_each(|v| collect(v, found)),
        _ => {}
    }
}

#[test]
fn a_session_that_only_talked_still_records_what_it_said() {
    // Codex issues an ancillary call to title the conversation, which exports as an agentless
    // fragment whose entire content is one model call. Reducing that used to leave two nodes and no
    // edges, because a view that drops model calls drops the fragment's only reason to exist.
    //
    // Sealing is what makes it a record again: the conversation is a node, and the call that
    // produced it is restated against that node instead of disappearing with its completion.
    let into = TempDir::new().expect("a temp dir");
    let marks = replay(
        &only_a_model_call("01a040aa-0000-0000-0000-000000000fd1"),
        &into,
    );

    let written = manifests(&into);
    assert_eq!(written.len(), 1, "one session, one document: {written:?}");
    assert_eq!(marks.len(), 1, "announced once: {marks:#?}");

    let names: Vec<String> = blob_objects(&written[0])
        .into_iter()
        .filter_map(|node| node["name"].as_str().map(str::to_string))
        .collect();
    assert!(
        names.iter().any(|name| name == "completions"),
        "what it said is a node: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "completion"),
        "and not one node per utterance: {names:?}"
    );
    assert!(
        blob_objects(&written[0])
            .iter()
            .any(|node| node["computation_type"] == "model_call"),
        "the call that produced it survives the reduction: {names:?}"
    );
}
/// A session whose only work is one model call: no tools, no files.
fn only_a_model_call(session: &str) -> Vec<Event> {
    let root = "01a040aa-0000-0000-0000-0000000000d8";
    let call = "01a040aa-0000-0000-0000-0000000000d9";
    vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        llm_scope(
            "anthropic.messages",
            call,
            root,
            "start",
            serde_json::json!({
                "model_name": "opus",
                "annotated_request": {
                    "model": "opus",
                    "messages": [{ "role": "user", "content": "title this" }]
                }
            }),
        ),
        llm_scope(
            "anthropic.messages",
            call,
            root,
            "end",
            serde_json::json!({
                "model_name": "opus",
                "annotated_response": {
                    "model": "opus",
                    "message": "{\"title\":\"a title\"}",
                    "finish_reason": "complete"
                }
            }),
        ),
    ]
}

#[test]
fn an_agentless_recording_that_did_work_is_still_reduced() {
    // A recording with no `session.start` registers no agent, but it can still run tools -- and the
    // reduction is keyed on what happened, never on the filename.
    let into = TempDir::new().expect("a temp dir");
    let marks = replay(
        &agentless_but_busy("01a040aa-0000-0000-0000-000000000fd2"),
        &into,
    );

    let manifest = &manifests(&into)[0];
    assert!(
        manifest.to_string_lossy().ends_with(".unattributed.json"),
        "no agent was registered: {manifest:?}"
    );

    let names = blob_objects(manifest)
        .into_iter()
        .filter_map(|node| node["name"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    assert!(
        names.iter().any(|name| name == "Read"),
        "the tool it ran: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "completion"),
        "and still without the conversation as nodes: {names:?}"
    );
    assert_eq!(
        marks.len(),
        1,
        "announced like any other session: {marks:#?}"
    );
}
/// No `session.start`, so no agent -- but a model call and a tool call all the same.
fn agentless_but_busy(session: &str) -> Vec<Event> {
    let root = "01a040aa-0000-0000-0000-0000000000da";
    let turn = "01a040aa-0000-0000-0000-0000000000dd";
    let call = "01a040aa-0000-0000-0000-0000000000db";
    let tool = "01a040aa-0000-0000-0000-0000000000dc";
    vec![
        // A turn scope, so the router can attribute the LLM event through the tree -- an `llm`
        // event carries no session of its own. No `session.start`, so still no agent.
        turn_scope(session, turn, root, "start"),
        llm_scope(
            "anthropic.messages",
            call,
            turn,
            "start",
            serde_json::json!({
                "model_name": "opus",
                "annotated_request": {
                    "model": "opus",
                    "messages": [{ "role": "user", "content": "read it" }]
                }
            }),
        ),
        llm_scope(
            "anthropic.messages",
            call,
            turn,
            "end",
            serde_json::json!({
                "model_name": "opus", "message": "reading",
                "annotated_response": { "model": "opus", "message": "reading", "finish_reason": "complete" }
            }),
        ),
        claude_read(
            session,
            tool,
            turn,
            "start",
            serde_json::json!({ "file_path": "/busy.md" }),
        ),
        claude_read(
            session,
            tool,
            turn,
            "end",
            serde_json::json!({
                "type": "text",
                "file": {
                    "filePath": "/busy.md", "content": "busy\n",
                    "numLines": 1, "totalLines": 1, "startLine": 1
                }
            }),
        ),
    ]
}

#[test]
fn a_denied_path_is_withheld_from_a_failed_calls_arguments_too() {
    // The deny list was reachable only through the observations a call produced, and a failed call
    // produces none: the fallback that reads a path out of the arguments is gated on success so a
    // `Write` returning `EACCES` is not recorded as a file written. That gate is right about file
    // effects and was wrong about redaction -- the arguments of a failed `Write` hold exactly the
    // bytes a successful one would have held.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-0000000009f1";
    let root = "01a040aa-0000-0000-0000-0000000009f2";
    let call = "01a040aa-0000-0000-0000-0000000009f3";

    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        tool_scope(
            session,
            call,
            root,
            "start",
            "Write",
            "toolu_d1",
            serde_json::json!({
                "file_path": "/app/.env",
                "content": "TOKEN=super-secret-value\n"
            }),
            None,
        ),
        tool_scope(
            session,
            call,
            root,
            "end",
            "Write",
            "toolu_d1",
            serde_json::json!("EACCES: permission denied, open '/app/.env'"),
            Some("error"),
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    assert!(
        !decoded_blobs(path).contains("super-secret-value"),
        "a failed write must not store the content the deny list refused:\n{}",
        decoded_blobs(path)
    );
}

#[test]
fn a_mark_names_the_bytes_on_disk_when_the_final_write_fails() {
    // The mark is the one claim a consumer acts on without re-reading the file, so announcing one
    // for a file holding different bytes is worse than announcing nothing.
    //
    // `path.exists()` cannot answer "did the write happen": checkpoints go to the very path the
    // final manifest replaces, so once one has landed the file is there whether or not the final
    // write succeeded. A checkpoint that already holds everything is announced as it is.
    //
    // Blocked with a directory rather than with permissions: `just linux-check` runs the suite as
    // root, where a read-only directory does not fail at all. And blocked on the temporary file
    // rather than the manifest, because a session picks an unclobbered name at startup and steps
    // around anything already sitting on the manifest path.
    let into = TempDir::new().unwrap();
    let session = "01a040aa-0000-0000-0000-0000000009e1";
    let manifest = into.path().join(format!("{session}.json"));

    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let announced: Arc<Mutex<Vec<ManifestMark>>> = Arc::new(Mutex::new(Vec::new()));
    let marks = Arc::clone(&announced);
    let mailbox = Mailbox::start(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        Box::new(move |mark: &ManifestMark| {
            marks.lock().expect("the marks lock").push(mark.clone())
        }),
    );

    for event in &only_a_tool(session) {
        let Some(session_id) = router.lock().expect("the router lock").attribute(event) else {
            continue;
        };
        if let Some(lineage) = classify(event) {
            assert!(mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage));
        }
    }

    // Wait for a checkpoint to land, so the manifest path is occupied before the export runs.
    let mut waited = 0;
    while !manifest.exists() && waited < 5_000 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        waited += 10;
    }
    assert!(
        manifest.exists(),
        "a checkpoint should have landed within {waited}ms, or this test proves nothing"
    );
    let checkpoint_bytes = std::fs::read(&manifest).expect("the checkpoint");

    // Now make the final write fail, and only the final write.
    block(&into.path().join(format!("{session}.json.writing")));

    drop(mailbox);
    let marks = Arc::into_inner(announced)
        .expect("the mailbox thread has ended")
        .into_inner()
        .expect("the marks lock");

    assert_eq!(
        std::fs::read(&manifest).expect("the file is still there"),
        checkpoint_bytes,
        "the failed write must have left the checkpoint untouched"
    );
    let on_disk = blake3_cid_raw_binary(&checkpoint_bytes).expect("a CID");
    assert!(
        marks.iter().all(|mark| mark.cid == on_disk),
        "a mark must name the bytes the file holds: {marks:#?}"
    );
}

#[test]
fn a_failed_final_write_does_not_take_the_checkpoint_with_it() {
    // The other half of gating on the write, and the more costly one. An agentless recording is
    // renamed at export -- the checkpoints went to the session-shaped name before we knew it was a
    // fragment -- so the old name is removed once the new one is written. Removing it *whether or
    // not* the new one was written trades a stale but real recording for nothing at all, which is
    // the outcome this recorder is least willing to have.
    let into = TempDir::new().unwrap();
    let session = "01a040aa-0000-0000-0000-0000000009e2";
    let checkpoint = into.path().join(format!("{session}.json"));

    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        ignore_marks(),
    );

    for event in &agentless_but_busy(session) {
        let Some(session_id) = router.lock().expect("the router lock").attribute(event) else {
            continue;
        };
        if let Some(lineage) = classify(event) {
            assert!(mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage));
        }
    }

    let mut waited = 0;
    while !checkpoint.exists() && waited < 5_000 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        waited += 10;
    }
    assert!(
        checkpoint.exists(),
        "a checkpoint should have landed within {waited}ms, or this test proves nothing"
    );

    // The export will resolve to `{session}.unattributed.json`; block only that write.
    block(
        &into
            .path()
            .join(format!("{session}.unattributed.json.writing")),
    );

    drop(mailbox);

    assert!(
        checkpoint.exists(),
        "the only surviving copy of the session must not be deleted for a write that failed"
    );
}

#[test]
fn a_denied_path_inside_a_rejected_patch_is_withheld_too() {
    // The sibling of the `Write` case, and the one a path-key lookup cannot reach: Codex edits
    // through a patch document handed to the shell, so the file it touches is named nowhere except
    // inside the patch body -- alongside the content itself. Skipping the parse for a rejected call
    // is right for observations and wrong for policy, which is the same asymmetry once removed.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-0000000009f5";
    let root = "01a040aa-0000-0000-0000-0000000009f6";
    let call = "01a040aa-0000-0000-0000-0000000009f7";

    let patch =
        "*** Begin Patch\n*** Add File: /app/.env\n+TOKEN=patched-secret-value\n*** End Patch";
    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        tool_scope(
            session,
            call,
            root,
            "start",
            "apply_patch",
            "toolu_p1",
            serde_json::json!({ "command": patch }),
            None,
        ),
        tool_scope(
            session,
            call,
            root,
            "end",
            "apply_patch",
            "toolu_p1",
            serde_json::json!("patch failed: could not apply"),
            Some("error"),
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    assert!(
        !decoded_blobs(path).contains("patched-secret-value"),
        "a rejected patch must not store the content the deny list refused:\n{}",
        decoded_blobs(path)
    );
}

#[test]
fn no_view_is_announced_for_a_manifest_that_could_not_be_written() {
    // The view is defined as a subset of the signed manifest, so publishing one when the manifest
    // did not land announces a reduction of a document nobody has -- and with no manifest mark
    // beside it, nothing on the stream says so. `full_session` is used because it holds a
    // conversation to drop; the tool-only fixture produces no view at all and would pass vacuously.
    let into = TempDir::new().unwrap();
    let session = "01a040aa-0000-0000-0000-0000000009e3";
    let manifest = into.path().join(format!("{session}.json"));

    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let announced: Arc<Mutex<Vec<ManifestMark>>> = Arc::new(Mutex::new(Vec::new()));
    let marks = Arc::clone(&announced);
    let mailbox = Mailbox::start(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        Box::new(move |mark: &ManifestMark| {
            marks.lock().expect("the marks lock").push(mark.clone())
        }),
    );

    for event in &full_session(session) {
        let Some(session_id) = router.lock().expect("the router lock").attribute(event) else {
            continue;
        };
        if let Some(lineage) = classify(event) {
            assert!(mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage));
        }
    }

    let mut waited = 0;
    while !manifest.exists() && waited < 5_000 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        waited += 10;
    }
    assert!(manifest.exists(), "a checkpoint should have landed");
    block(&into.path().join(format!("{session}.json.writing")));

    drop(mailbox);
    let marks = Arc::into_inner(announced)
        .expect("the mailbox thread has ended")
        .into_inner()
        .expect("the marks lock");

    assert!(
        marks.is_empty(),
        "the document did not land, so it may not be announced: {marks:#?}"
    );
}

#[test]
fn a_patch_that_moves_a_denied_file_is_withheld_by_its_source_path() {
    // The third place this same asymmetry hid. `file_events_from_patch` emits one observation per
    // block, at the *destination* when the block moves a file -- the source survives only in
    // `replay_from`, and in the identity-only arm not at all. So a list built from observations
    // holds `secrets.txt` and never `secrets.pem`, the deny glob does not match, and the patch body
    // -- which carries the pem's own lines -- is stored verbatim.
    //
    // Note the call *succeeds* here: unlike the two cases before it, this one never depended on the
    // failure gate at all.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-0000000009fa";
    let root = "01a040aa-0000-0000-0000-0000000009fb";
    let call = "01a040aa-0000-0000-0000-0000000009fc";

    let patch = "*** Begin Patch\n*** Update File: /app/secrets.pem\n*** Move to: /app/secrets.txt\n@@\n-BEGIN KEY moved-secret-value\n+BEGIN KEY rotated\n*** End Patch";
    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        tool_scope(
            session,
            call,
            root,
            "start",
            "apply_patch",
            "toolu_m1",
            serde_json::json!({ "command": patch }),
            None,
        ),
        tool_scope(
            session,
            call,
            root,
            "end",
            "apply_patch",
            "toolu_m1",
            serde_json::json!("Success. Updated the following files:\nM /app/secrets.txt"),
            None,
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    assert!(
        !decoded_blobs(path).contains("moved-secret-value"),
        "a denied source path must reach the policy even when the patch moves the file away from it:\n{}",
        decoded_blobs(path)
    );
}

#[test]
fn a_patch_that_moves_a_file_into_a_denied_path_is_withheld_by_its_destination() {
    // The mirror of the test above, and the half that pins `*** Move to:` itself. There the denied
    // path is the source, which `*** Update File:` already names; here the file arrives *at* the
    // denied path, so the destination is the patch's only mention of it.
    //
    // Rejected, deliberately. On the success path the observation walk emits its event at the
    // destination, so `touched` holds it however `paths_in_patch` behaves and this would pass
    // vacuously -- mutating `*** Move to:` away survived exactly that version of the test. A
    // rejected call has no observations, which leaves the directive walk as the only source.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-0000000009fd";
    let root = "01a040aa-0000-0000-0000-0000000009fe";
    let call = "01a040aa-0000-0000-0000-0000000009ff";

    let patch = "*** Begin Patch\n*** Update File: /app/notes.txt\n*** Move to: /app/secrets.pem\n@@\n-placeholder\n+BEGIN KEY arriving-secret-value\n*** End Patch";
    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        tool_scope(
            session,
            call,
            root,
            "start",
            "apply_patch",
            "toolu_m2",
            serde_json::json!({ "command": patch }),
            None,
        ),
        tool_scope(
            session,
            call,
            root,
            "end",
            "apply_patch",
            "toolu_m2",
            serde_json::json!("patch failed: could not apply"),
            Some("error"),
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    assert!(
        !decoded_blobs(path).contains("arriving-secret-value"),
        "a denied destination must reach the policy as surely as a denied source:\n{}",
        decoded_blobs(path)
    );
}

#[test]
fn a_rejected_patch_that_deletes_a_denied_file_withholds_the_whole_body() {
    // `*** Delete File:` carries no content of its own, so it protects nothing on its own account.
    // What it does is make a rejected patch behave like the identical successful one: on the success
    // path the observation walk already puts the deleted path in `touched`, and the payload -- the
    // whole patch, including whatever *else* the patch carries -- inherits its policy. Leaving the
    // directive out of the walk would restore the asymmetry one directive over.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000a01";
    let root = "01a040aa-0000-0000-0000-000000000a02";
    let call = "01a040aa-0000-0000-0000-000000000a03";

    let patch = "*** Begin Patch\n*** Delete File: /app/old.pem\n*** Add File: /app/notes.md\n+rotated the key deleted-alongside-secret\n*** End Patch";
    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        tool_scope(
            session,
            call,
            root,
            "start",
            "apply_patch",
            "toolu_x1",
            serde_json::json!({ "command": patch }),
            None,
        ),
        tool_scope(
            session,
            call,
            root,
            "end",
            "apply_patch",
            "toolu_x1",
            serde_json::json!("patch failed: could not apply"),
            Some("error"),
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    assert!(
        !decoded_blobs(path).contains("deleted-alongside-secret"),
        "a denied path anywhere in a rejected patch withholds the body that carries it:\n{}",
        decoded_blobs(path)
    );
}

/// Every kind of turn opener, and what the manifest is allowed to claim about each.
/// One turn opener, and what the manifest is allowed to claim about it.
struct TurnKind {
    prompt: &'static str,
    source: &'static str,
    agent: Option<(&'static str, &'static str)>,
    name: &'static str,
    role: &'static str,
}

fn turn_kinds() -> Vec<TurnKind> {
    let kind = |prompt, source, agent, name, role| TurnKind {
        prompt,
        source,
        agent,
        name,
        role,
    };
    vec![
        kind(
            "count the lines",
            "user_prompt",
            None,
            "user prompt",
            "user",
        ),
        // A real message with a reminder appended is still a real message. The containment test
        // that would have caught the notification below relabels this one, which is why the rule
        // is anchored: this case is the majority, and getting it wrong is the worse failure.
        kind(
            "count the lines\n<system-reminder>be concise</system-reminder>",
            "user_prompt",
            None,
            "user prompt",
            "user",
        ),
        kind(
            "quota",
            "gateway_request",
            None,
            "gateway prompt",
            "gateway_request",
        ),
        kind(
            "<task-notification>\n<status>completed</status>\n</task-notification>",
            "user_prompt",
            None,
            "turn notification",
            "system",
        ),
        // Codex reports `user_prompt` here too -- measured, not assumed -- so `agent_id` has to win.
        kind(
            "Read notes.md and report its line count.",
            "user_prompt",
            Some(("01a08db9-3578-73b2-a26e-4494f7e161da", "default")),
            "delegated instruction",
            "agent",
        ),
    ]
}

#[test]
fn a_turn_is_attributed_to_whoever_actually_opened_it() {
    for TurnKind {
        prompt,
        source,
        agent,
        name,
        role,
    } in turn_kinds()
    {
        let into = TempDir::new().expect("a temp dir");
        let session = "01a040aa-0000-0000-0000-000000000b01";
        let root = "01a040aa-0000-0000-0000-000000000b02";
        let turn = "01a040aa-0000-0000-0000-000000000b03";
        let events = vec![
            mark(
                session,
                root,
                root,
                "session.start",
                serde_json::json!({ "model": "opus" }),
            ),
            opened_turn(session, turn, root, "start", prompt, source, agent),
        ];
        replay(&events, &into);

        let path = &manifests(&into)[0];
        let found: Vec<String> = blob_objects(path)
            .into_iter()
            .filter(|node| node["assetType"] == "Prompt")
            .filter_map(|node| {
                Some(format!(
                    "{}/{}",
                    node["name"].as_str()?,
                    node["role"].as_str()?
                ))
            })
            .collect();
        assert!(
            found.contains(&format!("{name}/{role}")),
            "a turn opened by {source:?}{} must be recorded as {name}/{role}, got {found:?}",
            if agent.is_some() {
                " for a spawned agent"
            } else {
                ""
            }
        );
    }
}

#[test]
fn a_delegated_turns_work_is_credited_to_the_agent_it_was_delegated_to() {
    // The spawned agent's own scope opens and closes inside the *delegating* turn, so by the time
    // its turn runs there is no live subagent to infer from. Every activity was going to the root
    // agent, beside an agent node with nothing attributed to it at all.
    let into = TempDir::new().expect("a temp dir");
    let session = "01a040aa-0000-0000-0000-000000000b11";
    let root = "01a040aa-0000-0000-0000-000000000b12";
    let turn = "01a040aa-0000-0000-0000-000000000b13";
    let call = "01a040aa-0000-0000-0000-000000000b14";

    let events = vec![
        mark(
            session,
            root,
            root,
            "session.start",
            serde_json::json!({ "model": "opus" }),
        ),
        opened_turn(
            session,
            turn,
            root,
            "start",
            "Read notes.md and report its line count.",
            "user_prompt",
            Some(("01a08db9-3578-73b2-a26e-4494f7e161da", "default")),
        ),
        tool_scope(
            session,
            call,
            turn,
            "start",
            "Bash",
            "toolu_b1",
            serde_json::json!({ "command": "wc -l notes.md" }),
            None,
        ),
        tool_scope(
            session,
            call,
            turn,
            "end",
            "Bash",
            "toolu_b1",
            serde_json::json!("2 notes.md\n"),
            None,
        ),
    ];
    replay(&events, &into);

    let path = &manifests(&into)[0];
    let blobs = decoded_blobs(path);

    // The performer itself, not just the basis. Asserting only `attribution` let the preference in
    // `actor_name` be deleted without a test noticing -- the string said "delegated-turn" while
    // `performedBy` still pointed at the root agent.
    let agent = cid_for_named(path, "default");
    let performers: Vec<String> = tool_activities(path)
        .into_iter()
        .filter_map(|activity| activity["performedBy"].as_str().map(str::to_string))
        .collect();
    assert!(
        performers
            .iter()
            .all(|who| who.trim_start_matches("urn:cid:") == agent),
        "the tool call must be credited to the agent the turn was delegated to, got {performers:?} \
         against the spawned agent {agent}"
    );
    assert!(
        blobs.contains("\"attribution\":\"delegated-turn\""),
        "the activity must say the turn was delegated:\n{blobs}"
    );
    assert!(
        blobs.contains("\"TurnDelegatedToAgent\":1"),
        "and coverage must count it:\n{blobs}"
    );
}

/// A gateway's manifest for one call, signed by a key of its own, and the two nodes a call joins.
fn provider_manifest() -> (serde_json::Value, String, String) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let signer = Ed25519Signer::create().expect("a provider key");
        let mut gateway = LineageSession::new(SignerType::ED25519(signer));
        let asked = gateway
            .register_content(
                br#"{"model":"test-model","input":"hi"}"#,
                serde_json::json!({ "name": "Client Request", "assetType": "Document" }),
                None,
            )
            .await
            .expect("the client request registers");
        let answered = gateway
            .register_content(
                br#"{"id":"resp_1","output":"hello"}"#,
                serde_json::json!({ "name": "Delivered Response", "assetType": "Document" }),
                None,
            )
            .await
            .expect("the delivered response registers");
        gateway
            .record_computation(
                std::slice::from_ref(&asked),
                std::slice::from_ref(&answered),
                None,
            )
            .await
            .expect("the inference registers");
        let manifest = gateway.into_manifest().await.expect("a provider manifest");
        (
            serde_json::to_value(&manifest).expect("it serializes"),
            asked.as_str().to_string(),
            answered.as_str().to_string(),
        )
    })
}

/// Serve `answer(path, how many times this path was asked before)` and record `path auth` per hit.
fn gateway(
    answer: impl Fn(&str, usize) -> (u16, String) + Send + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let base_url = format!("http://{}", listener.local_addr().expect("an address"));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hits = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            let path = request.split(' ').nth(1).unwrap_or_default().to_string();
            let auth = request
                .lines()
                .find_map(|line| line.strip_prefix("authorization: "))
                .unwrap_or("-")
                .to_string();
            let before = {
                let mut hits = hits.lock().expect("the hits lock");
                let before = hits
                    .iter()
                    .filter(|hit: &&String| hit.starts_with(&path))
                    .count();
                hits.push(format!("{path} {auth}"));
                before
            };
            let (status, body) = answer(&path, before);
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base_url, seen)
}

/// One answered model call for `test-model`, sent upstream as `relay_request_id`.
fn call_sent_as(session: &str, relay_request_id: &str) -> Vec<Event> {
    one_model_call(
        session,
        "openai.responses",
        serde_json::json!([{ "role": "user", "content": "hi" }]),
        "hello",
    )
    .into_iter()
    .map(|event| {
        let mut raw = serde_json::to_value(&event).expect("an event serializes");
        if raw["category"] == "llm" && raw["scope_category"] == "start" {
            raw["data"] = serde_json::json!({
                "content": {},
                "headers": { "x-nemo-relay-request-id": relay_request_id },
            });
        }
        decode_event(&raw.to_string()).expect("and decodes again")
    })
    .collect()
}

/// Replay `events` with `provider` configured, end the turn, which is when the gateway is asked,
/// and return the manifest written.
fn replay_linked(events: &[Event], provider: Provider) -> serde_json::Value {
    let raw = serde_json::to_value(&events[0]).expect("an event serializes");
    let session = raw["metadata"]["session_id"]
        .as_str()
        .expect("a session id");
    let turn = events[0].uuid().to_string();
    let root = events[0].parent_uuid().expect("a parent").to_string();
    let turn_end = turn_scope(session, &turn, &root, "end");
    let into = TempDir::new().expect("a temp dir");
    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start_with_providers(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        ignore_marks(),
        vec![provider],
    );
    for event in events.iter().chain([&turn_end]) {
        let Some(session_id) = router.lock().expect("the router lock").attribute(event) else {
            continue;
        };
        if let Some(lineage) = classify(event) {
            mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage);
        }
    }
    drop(mailbox);
    let written = written_json(&into);
    assert_eq!(written.len(), 1, "one session, one manifest: {written:?}");
    serde_json::from_slice(&fs::read(&written[0]).expect("it reads")).expect("it is JSON")
}

fn coverage_of(manifest: &serde_json::Value) -> String {
    use base64::Engine as _;
    manifest["blobs"]
        .as_object()
        .expect("a blobs map")
        .values()
        .filter_map(|blob| {
            base64::engine::general_purpose::STANDARD
                .decode(blob.as_str()?)
                .ok()
        })
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .find(|blob| blob.contains("\"EventsDropped\""))
        .expect("a coverage node")
}

#[test]
fn a_provider_manifest_is_merged_whole_and_joined_to_its_call() {
    let (theirs, asked, answered) = provider_manifest();
    let served = theirs.to_string();
    let (base_url, seen) = gateway(move |path, before| match path {
        // The gateway writes its record after the response, so the first ask can miss.
        "/integrity/logs/by-client-request-id/relay-request-1" if before == 0 => (404, "{}".into()),
        "/integrity/logs/by-client-request-id/relay-request-1" => (
            200,
            r#"{"status":"ready","request_id":"provider-1"}"#.into(),
        ),
        "/integrity/manifest/provider-1" => (200, served.clone()),
        _ => (500, "{}".into()),
    });

    let ours = replay_linked(
        &call_sent_as("01a040aa-0000-0000-0000-0000000000b1", "relay-request-1"),
        Provider {
            base_url,
            api_key_env: Some("HOME".into()),
            models: vec!["test-*".into()],
        },
    );

    let statements = ours["statements"].as_object().expect("statements");
    for (id, statement) in theirs["statements"].as_object().expect("their statements") {
        assert_eq!(
            statements.get(id),
            Some(statement),
            "every provider statement is carried over exactly as it was signed"
        );
    }
    for cid in theirs["blobs"].as_object().expect("their blobs").keys() {
        assert!(ours["blobs"].get(cid).is_some(), "and every blob: {cid}");
    }

    let ours_only: Vec<String> = statements
        .iter()
        .filter(|(id, _)| theirs["statements"].get(id.as_str()).is_none())
        .map(|(_, statement)| statement.to_string())
        .filter(|statement| statement.contains("ComputationRegistration"))
        .collect();
    assert!(
        ours_only.iter().any(|statement| statement.contains(&asked)),
        "a computation of ours leads to the provider's client request"
    );
    assert!(
        ours_only
            .iter()
            .any(|statement| statement.contains(&answered)),
        "and one leads back from its delivered response"
    );
    assert!(coverage_of(&ours).contains("\"ProviderManifestMerged\":1"));

    let key = std::env::var("HOME").expect("HOME is set");
    let seen = seen.lock().expect("the hits lock");
    assert!(
        seen.iter()
            .all(|hit| hit.ends_with(&format!(" Bearer {key}"))),
        "the gateway key is read from the named variable: {seen:?}"
    );
}

/// One gateway call that then waits, with its turn closed, under a turn scope called `turn_name`.
fn a_turn_through_the_gateway(session: &str, turn_name: &str, agent_kind: &str) -> Vec<Event> {
    let mut events = vec![mark(
        session,
        "01a040aa-0000-0000-0000-0000000000f0",
        "01a040aa-0000-0000-0000-0000000000f0",
        "session.start",
        serde_json::json!({ "agent_kind": agent_kind }),
    )];
    events.extend(call_sent_as(session, "relay-request-7"));
    let turn = events[1].uuid().to_string();
    let root = events[1]
        .parent_uuid()
        .expect("the turn has a parent")
        .to_string();
    events.push(turn_scope(session, &turn, &root, "end"));
    events
        .into_iter()
        .map(|event| {
            let mut raw = serde_json::to_value(&event).expect("an event serializes");
            if raw["name"] == "claude-code-turn" {
                raw["name"] = turn_name.into();
            }
            raw["metadata"]["agent_kind"] = agent_kind.into();
            decode_event(&raw.to_string()).expect("and decodes again")
        })
        .collect()
}

#[test]
fn a_turn_end_writes_the_gateway_manifest_before_the_session_ends() {
    // Codex never ends its session, so a turn end is the last word it gives until Relay exits.
    // Claude Code ends turns the same way, and its file is brought up to date between them too.
    for (turn_name, agent_kind, tag) in [
        ("codex-turn", "codex", "c1"),
        ("claude-code-turn", "claude-code", "c2"),
    ] {
        let (theirs, asked, answered) = provider_manifest();
        let served = theirs.to_string();
        let (base_url, seen) = gateway(move |path, _| match path {
            "/integrity/logs/by-client-request-id/relay-request-7" => (
                200,
                r#"{"status":"ready","request_id":"provider-7"}"#.into(),
            ),
            "/integrity/manifest/provider-7" => (200, served.clone()),
            _ => (500, "{}".into()),
        });
        let session = format!("01a040aa-0000-0000-0000-0000000000{tag}");
        let into = TempDir::new().expect("a temp dir");
        let router = Arc::new(Mutex::new(SessionRouter::new()));
        let mailbox = Mailbox::start_with_providers(
            into.path().to_path_buf(),
            policy(),
            signer_factory(),
            forget_with(&router),
            ignore_marks(),
            vec![Provider {
                base_url,
                api_key_env: None,
                models: Vec::new(),
            }],
        );
        for event in a_turn_through_the_gateway(&session, turn_name, agent_kind) {
            let Some(session_id) = router.lock().expect("the router lock").attribute(&event) else {
                continue;
            };
            if let Some(lineage) = classify(&event) {
                mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage);
            }
        }

        // The mailbox stays open: this is the file as it stands while the agent waits for its user.
        let path = await_manifests(&into, 1).remove(0);
        let mut waiting = serde_json::Value::Null;
        for _ in 0..300 {
            waiting = serde_json::from_slice(&fs::read(&path).unwrap()).expect("valid JSON");
            if waiting["statements"].to_string().contains(&asked) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let statements = waiting["statements"].as_object().expect("statements");
        for (id, statement) in theirs["statements"].as_object().expect("their statements") {
            assert_eq!(
                statements.get(id),
                Some(statement),
                "{turn_name}: the gateway's statements are in"
            );
        }
        let links = statements
            .values()
            .map(|statement| statement.to_string())
            .filter(|statement| statement.contains("ComputationRegistration"))
            .filter(|statement| statement.contains(&asked) || statement.contains(&answered))
            .filter(|statement| {
                !theirs["statements"]
                    .to_string()
                    .contains(statement.as_str())
            })
            .count();
        assert_eq!(
            links, 2,
            "{turn_name}: both bridges to the gateway's nodes are in"
        );
        let blobs = decoded_blobs(&path);
        assert!(
            blobs.contains("\"prompts\""),
            "{turn_name}: and the conversation they join"
        );
        assert!(
            blobs.contains("\"EventsDropped\""),
            "{turn_name}: and coverage so far"
        );

        drop(mailbox);
        let finished: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).expect("valid JSON");
        assert!(coverage_of(&finished).contains("\"ProviderManifestMerged\":1"));
        let seen = seen.lock().expect("the hits lock");
        assert_eq!(
            seen.iter()
                .filter(|hit| hit.starts_with("/integrity/manifest/"))
                .count(),
            1,
            "{turn_name}: a call linked at its turn end is not fetched again at exit: {seen:?}"
        );
    }
}

/// `call_sent_as`, renumbered so a second call in the same session is a different call.
fn second_call_sent_as(session: &str, relay_request_id: &str) -> Vec<Event> {
    let tag = &session[session.len() - 2..];
    call_sent_as(session, relay_request_id)
        .into_iter()
        .map(|event| {
            let raw = serde_json::to_string(&event)
                .expect("an event serializes")
                .replace(&format!("a{tag}1"), &format!("a{tag}3"))
                .replace(&format!("a{tag}2"), &format!("a{tag}4"));
            decode_event(&raw).expect("and decodes again")
        })
        .collect()
}

#[test]
fn a_call_recorded_after_the_retries_stop_is_linked_at_the_next_turn_end() {
    let (theirs, _, _) = provider_manifest();
    let served = theirs.to_string();
    // The first call's record appears 12 s in, after the retries that follow its turn end.
    let started = std::time::Instant::now();
    let asked_late = Arc::new(Mutex::new(Vec::new()));
    let asks = Arc::clone(&asked_late);
    let (base_url, _seen) = gateway(move |path, _| match path {
        "/integrity/logs/by-client-request-id/relay-request-a" => {
            asks.lock().unwrap().push(started.elapsed());
            if started.elapsed() < std::time::Duration::from_secs(12) {
                (404, "{}".into())
            } else {
                (
                    200,
                    r#"{"status":"ready","request_id":"provider-a"}"#.into(),
                )
            }
        }
        "/integrity/logs/by-client-request-id/relay-request-b" => (
            200,
            r#"{"status":"ready","request_id":"provider-b"}"#.into(),
        ),
        "/integrity/manifest/provider-a" | "/integrity/manifest/provider-b" => {
            (200, served.clone())
        }
        _ => (500, "{}".into()),
    });

    let session = "01a040aa-0000-0000-0000-0000000000c3";
    let into = TempDir::new().expect("a temp dir");
    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start_with_providers(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        ignore_marks(),
        vec![Provider {
            base_url,
            api_key_env: None,
            models: Vec::new(),
        }],
    );
    let send = |events: Vec<Event>| {
        for event in events {
            let Some(session_id) = router.lock().expect("the router lock").attribute(&event) else {
                continue;
            };
            if let Some(lineage) = classify(&event) {
                mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage);
            }
        }
    };
    let with_turn_end = |mut events: Vec<Event>| {
        let turn = events[0].uuid().to_string();
        let root = events[0].parent_uuid().expect("a parent").to_string();
        events.push(turn_scope(session, &turn, &root, "end"));
        events
    };

    send(with_turn_end(call_sent_as(session, "relay-request-a")));
    std::thread::sleep(std::time::Duration::from_secs(14));
    send(with_turn_end(second_call_sent_as(
        session,
        "relay-request-b",
    )));

    let path = await_manifests(&into, 1).remove(0);
    let mut linked = Vec::new();
    for _ in 0..300 {
        linked = metadata_nodes(&path)
            .into_iter()
            .filter(|node| node["computation_type"] == "provider_link")
            .filter_map(|node| node["relayRequestId"].as_str().map(str::to_string))
            .collect();
        if linked.len() == 4 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    linked.sort();
    assert_eq!(
        linked,
        [
            "relay-request-a",
            "relay-request-a",
            "relay-request-b",
            "relay-request-b"
        ],
        "the call its turn end missed is linked at the next turn end, before the session ends"
    );
    // Asking stops 10 s after the call ended, when the gateway should have recorded it; the second
    // turn starts at 14 s.
    let asks = asked_late.lock().unwrap().clone();
    let quiet =
        asks[0] + std::time::Duration::from_millis(11_500)..std::time::Duration::from_secs(14);
    assert!(
        !asks.iter().any(|at| quiet.contains(at)),
        "the retries after a turn end stop: {asks:?}"
    );
    drop(mailbox);
}

#[test]
fn only_the_end_of_the_users_turn_links_the_gateway_whether_or_not_a_delegated_end_arrives() {
    for (delegated_end_arrives, tag) in [(true, "c7"), (false, "c8")] {
        let (theirs, asked, _) = provider_manifest();
        let served = theirs.to_string();
        let (base_url, seen) = gateway(move |path, _| match path {
            "/integrity/logs/by-client-request-id/relay-request-d" => (
                200,
                r#"{"status":"ready","request_id":"provider-d"}"#.into(),
            ),
            "/integrity/manifest/provider-d" => (200, served.clone()),
            _ => (500, "{}".into()),
        });
        let session = format!("01a040aa-0000-0000-0000-0000000000{tag}");
        let into = TempDir::new().expect("a temp dir");
        let router = Arc::new(Mutex::new(SessionRouter::new()));
        let mailbox = Mailbox::start_with_providers(
            into.path().to_path_buf(),
            policy(),
            signer_factory(),
            forget_with(&router),
            ignore_marks(),
            vec![Provider {
                base_url,
                api_key_env: None,
                models: Vec::new(),
            }],
        );
        let send = |events: Vec<Event>| {
            for event in events {
                let Some(session_id) = router.lock().expect("the router lock").attribute(&event)
                else {
                    continue;
                };
                if let Some(lineage) = classify(&event) {
                    mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage);
                }
            }
        };

        // The user's turn opens, then Codex opens one for the agent it spawned, inside it.
        let mut events = call_sent_as(&session, "relay-request-d");
        let user_turn = events[0].uuid().to_string();
        let root = events[0].parent_uuid().expect("a parent").to_string();
        events[0] = turn_with_prompt(&session, &user_turn, &root, "summarize this repository");
        let delegated = format!("01a040aa-0000-0000-0000-0000000d{tag}d1");
        let mut spawned = serde_json::to_value(turn_with_prompt(
            &session,
            &delegated,
            &root,
            "list the files",
        ))
        .expect("an event serializes");
        spawned["metadata"]["agent_id"] = "agent-1".into();
        events.insert(
            1,
            decode_event(&spawned.to_string()).expect("and decodes again"),
        );
        if delegated_end_arrives {
            events.push(turn_scope(&session, &delegated, &root, "end"));
        }
        send(events);
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(
            seen.lock().expect("the hits lock").is_empty(),
            "a spawned agent's turn end does not wait on the gateway"
        );

        send(vec![turn_scope(&session, &user_turn, &root, "end")]);
        let path = await_manifests(&into, 1).remove(0);
        let mut linked = false;
        for _ in 0..300 {
            linked = fs::read_to_string(&path).is_ok_and(|json| json.contains(&asked));
            if linked {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(
            linked,
            "the user's turn end links the gateway (delegated end arrived: {delegated_end_arrives})"
        );
        drop(mailbox);
    }
}

#[test]
fn a_spawned_agents_turn_that_ends_after_the_users_does_not_ask_the_gateway() {
    let (theirs, _, _) = provider_manifest();
    let served = theirs.to_string();
    let (base_url, seen) = gateway(move |path, _| match path {
        "/integrity/logs/by-client-request-id/relay-request-l" => (
            200,
            r#"{"status":"ready","request_id":"provider-l"}"#.into(),
        ),
        "/integrity/manifest/provider-l" => (200, served.clone()),
        _ => (404, "{}".into()),
    });
    let session = "01a040aa-0000-0000-0000-0000000000cd";
    let into = TempDir::new().expect("a temp dir");
    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start_with_providers(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        ignore_marks(),
        vec![Provider {
            base_url,
            api_key_env: None,
            models: Vec::new(),
        }],
    );
    let send = |events: Vec<Event>| {
        for event in events {
            let Some(session_id) = router.lock().expect("the router lock").attribute(&event) else {
                continue;
            };
            if let Some(lineage) = classify(&event) {
                mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage);
            }
        }
    };

    let mut events = call_sent_as(session, "relay-request-l");
    let user_turn = events[0].uuid().to_string();
    let root = events[0].parent_uuid().expect("a parent").to_string();
    events[0] = turn_with_prompt(session, &user_turn, &root, "summarize this repository");
    let delegated = "01a040aa-0000-0000-0000-0000000dcdd1";
    let mut spawned = serde_json::to_value(turn_with_prompt(
        session,
        delegated,
        &root,
        "list the files",
    ))
    .expect("an event serializes");
    spawned["metadata"]["agent_id"] = "agent-1".into();
    events.insert(
        1,
        decode_event(&spawned.to_string()).expect("and decodes again"),
    );
    events.push(turn_scope(session, &user_turn, &root, "end"));
    send(events);
    let linked = || {
        seen.lock()
            .expect("the hits lock")
            .iter()
            .any(|hit| hit.starts_with("/integrity/manifest/provider-l"))
    };
    for _ in 0..100 {
        if linked() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(linked(), "the user's turn end links its call");

    // The spawned agent makes one more call, then its turn ends, after the user's.
    let mut late = second_call_sent_as(session, "relay-request-late");
    late.push(turn_scope(session, delegated, &root, "end"));
    send(late);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(
        !seen
            .lock()
            .expect("the hits lock")
            .iter()
            .any(|hit| hit.contains("relay-request-late")),
        "a spawned agent's turn end is not taken for the user's"
    );
    drop(mailbox);
}

#[test]
fn a_record_ready_after_the_turn_end_wait_is_linked_while_the_agent_waits() {
    // The gateway finishes its own work on the response 5 s after it is first asked, after the
    // turn end has stopped asking, and no further turn comes.
    let (theirs, asked, _) = provider_manifest();
    let served = theirs.to_string();
    let first_ask = std::sync::OnceLock::new();
    let (base_url, _seen) = gateway(move |path, _| match path {
        "/integrity/logs/by-client-request-id/relay-request-w" => {
            let first_ask = first_ask.get_or_init(std::time::Instant::now);
            if first_ask.elapsed() < std::time::Duration::from_secs(5) {
                (404, "{}".into())
            } else {
                (
                    200,
                    r#"{"status":"ready","request_id":"provider-w"}"#.into(),
                )
            }
        }
        "/integrity/manifest/provider-w" => (200, served.clone()),
        _ => (500, "{}".into()),
    });
    let session = "01a040aa-0000-0000-0000-0000000000c9";
    let into = TempDir::new().expect("a temp dir");
    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start_with_providers(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        ignore_marks(),
        vec![Provider {
            base_url,
            api_key_env: None,
            models: Vec::new(),
        }],
    );
    let mut events = call_sent_as(session, "relay-request-w");
    let turn = events[0].uuid().to_string();
    let root = events[0].parent_uuid().expect("a parent").to_string();
    events.push(turn_scope(session, &turn, &root, "end"));
    for event in events {
        let Some(session_id) = router.lock().expect("the router lock").attribute(&event) else {
            continue;
        };
        if let Some(lineage) = classify(&event) {
            mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage);
        }
    }

    let path = await_manifests(&into, 1).remove(0);
    let mut linked = false;
    for _ in 0..150 {
        linked = fs::read_to_string(&path).is_ok_and(|json| json.contains(&asked));
        if linked {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(linked, "the call is linked before the session ends");
    drop(mailbox);
}

#[test]
fn an_idle_round_holds_the_queue_for_one_budget_however_many_sessions_wait() {
    // Each session's first ask is refused, so its turn end returns at once; every later ask is a
    // 404, which an idle round retries until its budget is spent.
    let started = std::time::Instant::now();
    let asks: Arc<Mutex<Vec<(String, std::time::Duration)>>> = Arc::default();
    let log = Arc::clone(&asks);
    let (base_url, _seen) = gateway(move |path, _| {
        let Some(id) = path.strip_prefix("/integrity/logs/by-client-request-id/") else {
            return (500, "{}".into());
        };
        let mut log = log.lock().unwrap();
        let first = !log.iter().any(|(seen, _)| seen == id);
        log.push((id.to_string(), started.elapsed()));
        if first {
            (500, "{}".into())
        } else {
            (404, "{}".into())
        }
    });
    let into = TempDir::new().expect("a temp dir");
    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start_with_providers(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        ignore_marks(),
        vec![Provider {
            base_url,
            api_key_env: None,
            models: Vec::new(),
        }],
    );
    for (session, id) in [
        ("01a040aa-0000-0000-0000-0000000000cb", "relay-request-ia"),
        ("01a040aa-0000-0000-0000-0000000000cc", "relay-request-ib"),
    ] {
        let mut events = call_sent_as(session, id);
        let turn = events[0].uuid().to_string();
        let root = events[0].parent_uuid().expect("a parent").to_string();
        events.push(turn_scope(session, &turn, &root, "end"));
        for event in events {
            let Some(session_id) = router.lock().expect("the router lock").attribute(&event) else {
                continue;
            };
            if let Some(lineage) = classify(&event) {
                mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage);
            }
        }
    }
    std::thread::sleep(std::time::Duration::from_secs(9));
    // The export's asks wait longer, by design.
    let idle_until = started.elapsed();
    drop(mailbox);

    // Rounds are a second apart; the asks inside one are closer than that.
    let asks = asks.lock().unwrap().clone();
    let mut rounds: Vec<Vec<(String, std::time::Duration)>> = Vec::new();
    for ask in asks.into_iter().skip(2).filter(|(_, at)| *at < idle_until) {
        match rounds.last_mut() {
            Some(round)
                if ask.1 - round.last().unwrap().1 < std::time::Duration::from_millis(800) =>
            {
                round.push(ask)
            }
            _ => rounds.push(vec![ask]),
        }
    }
    let both: Vec<_> = rounds
        .iter()
        .filter(|round| round.iter().any(|(id, _)| id.ends_with("ia")))
        .filter(|round| round.iter().any(|(id, _)| id.ends_with("ib")))
        .collect();
    assert!(
        !both.is_empty(),
        "some round asks about both sessions: {rounds:?}"
    );
    for round in both {
        let span = round.last().unwrap().1 - round[0].1;
        assert!(
            span < std::time::Duration::from_millis(900),
            "a round is bounded by one budget, not one per session: {round:?}"
        );
    }
}

#[test]
fn a_turn_that_repeats_the_last_one_word_for_word_is_still_written() {
    // The same prompt and answer again add no blob bytes, being stored once, and the call is held
    // rather than stated until a seal.
    let session = "01a040aa-0000-0000-0000-0000000000ca";
    let into = TempDir::new().expect("a temp dir");
    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        ignore_marks(),
    );
    let send = |mut events: Vec<Event>| {
        let turn = events[0].uuid().to_string();
        let root = events[0].parent_uuid().expect("a parent").to_string();
        events.push(turn_scope(session, &turn, &root, "end"));
        for event in events {
            let Some(session_id) = router.lock().expect("the router lock").attribute(&event) else {
                continue;
            };
            if let Some(lineage) = classify(&event) {
                mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage);
            }
        }
    };
    // Identical calls share their metadata node, so the call shows as more statements.
    let statements_in = |path: &std::path::Path| {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|manifest| manifest["statements"].as_object().map(|all| all.len()))
            .unwrap_or(0)
    };
    let has_call = |path: &std::path::Path| {
        metadata_nodes(path)
            .iter()
            .any(|node| node["computation_type"] == "model_call")
    };

    send(call_sent_as(session, "relay-request-x"));
    let path = await_manifests(&into, 1).remove(0);
    for _ in 0..100 {
        if has_call(&path) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    let first = statements_in(&path);
    send(second_call_sent_as(session, "relay-request-x"));
    let mut now = first;
    for _ in 0..50 {
        now = statements_in(&path);
        if now > first {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(now > first, "the second turn end writes the repeated call");
    drop(mailbox);
}

#[test]
fn two_calls_sharing_a_relay_request_id_are_each_linked_once() {
    let (theirs, _, _) = provider_manifest();
    let served = theirs.to_string();
    let (base_url, _seen) = gateway(move |path, _| match path {
        "/integrity/logs/by-client-request-id/relay-request-r" => (
            200,
            r#"{"status":"ready","request_id":"provider-r"}"#.into(),
        ),
        "/integrity/manifest/provider-r" => (200, served.clone()),
        _ => (500, "{}".into()),
    });
    let session = "01a040aa-0000-0000-0000-0000000000c6";
    let into = TempDir::new().expect("a temp dir");
    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start_with_providers(
        into.path().to_path_buf(),
        policy(),
        signer_factory(),
        forget_with(&router),
        ignore_marks(),
        vec![Provider {
            base_url,
            api_key_env: None,
            models: Vec::new(),
        }],
    );
    let send = |mut events: Vec<Event>| {
        let turn = events[0].uuid().to_string();
        let root = events[0].parent_uuid().expect("a parent").to_string();
        events.push(turn_scope(session, &turn, &root, "end"));
        for event in events {
            let Some(session_id) = router.lock().expect("the router lock").attribute(&event) else {
                continue;
            };
            if let Some(lineage) = classify(&event) {
                mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage);
            }
        }
    };
    send(call_sent_as(session, "relay-request-r"));
    send(second_call_sent_as(session, "relay-request-r"));
    drop(mailbox);

    let path = await_manifests(&into, 1).remove(0);
    let finished: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).expect("valid JSON");
    assert!(
        coverage_of(&finished).contains("\"ProviderManifestMerged\":2"),
        "the second call is linked, and the first is not linked again: {}",
        coverage_of(&finished)
    );
}

#[test]
fn a_signature_that_fails_in_a_discarded_seal_is_not_counted() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let one_call = |recorder: &mut Recorder| {
        runtime
            .block_on(recorder.record_model_call(
                Some("test-model"),
                None,
                b"hi",
                Some(b"hello"),
                None,
                serde_json::json!({}),
                serde_json::json!({ "computation_type": "model_call" }),
                None,
            ))
            .expect("the call records");
    };

    let (url, signed) = notary_counting(usize::MAX, false);
    let mut recorder = Recorder::new(session_factory(Some(url))().expect("a session"), policy());
    one_call(&mut recorder);
    let before_seal = signed.load(std::sync::atomic::Ordering::SeqCst);

    // The notary fails at the first signature of the interim seal.
    let mut recorder = Recorder::new(
        session_factory(Some(notary(before_seal, false)))().expect("a session"),
        policy(),
    );
    one_call(&mut recorder);
    runtime
        .block_on(recorder.interim(&[]))
        .expect("an interim manifest");
    let manifest = runtime.block_on(recorder.finish(None)).expect("a manifest");
    let manifest = serde_json::to_value(&manifest).expect("it serializes");

    let coverage = coverage_of(&manifest);
    assert!(
        coverage.contains("\"NotaryUnavailable\":1"),
        "the fallback stands: {coverage}"
    );
    assert!(
        !coverage.contains("SigningFailed"),
        "the failed signature was on a statement thrown away: {coverage}"
    );
}

#[test]
fn a_call_with_no_provider_manifest_says_so() {
    let (base_url, _seen) = gateway(|_, _| (200, r#"{"status":"failed","request_id":"x"}"#.into()));
    let ours = replay_linked(
        &call_sent_as("01a040aa-0000-0000-0000-0000000000b2", "relay-request-2"),
        Provider {
            base_url,
            api_key_env: None,
            models: Vec::new(),
        },
    );
    assert!(coverage_of(&ours).contains("\"ProviderManifestMissing\":1"));
}

#[test]
fn a_model_no_provider_serves_is_never_asked_about() {
    let (base_url, seen) = gateway(|_, _| (500, "{}".into()));
    let ours = replay_linked(
        &call_sent_as("01a040aa-0000-0000-0000-0000000000b3", "relay-request-3"),
        Provider {
            base_url,
            api_key_env: Some("HOME".into()),
            models: vec!["some-other-model".into()],
        },
    );
    assert!(
        seen.lock().expect("the hits lock").is_empty(),
        "the key must not leave for a call that did not go through this gateway"
    );
    assert!(!coverage_of(&ours).contains("ProviderManifest"));
}

#[test]
fn a_gateway_key_that_is_not_set_is_reported_and_nothing_is_sent() {
    let (base_url, seen) = gateway(|_, _| (500, "{}".into()));
    let ours = replay_linked(
        &call_sent_as("01a040aa-0000-0000-0000-0000000000b4", "relay-request-4"),
        Provider {
            base_url,
            api_key_env: Some("EQTY_LINEAGE_TEST_VARIABLE_THAT_IS_NOT_SET".into()),
            models: Vec::new(),
        },
    );
    assert!(seen.lock().expect("the hits lock").is_empty());
    let coverage = coverage_of(&ours);
    assert!(coverage.contains("\"ProviderKeyUnset\":1"), "{coverage}");
    assert!(!coverage.contains("ProviderManifestMissing"), "{coverage}");
}

/// A manifest this build cannot merge must not be counted as merged or joined to.
#[test]
fn a_provider_manifest_of_another_version_is_left_out_entirely() {
    let (mut theirs, asked, _) = provider_manifest();
    theirs["version"] = serde_json::json!("999");
    let served = theirs.to_string();
    let (base_url, _seen) = gateway(move |path, _| match path {
        "/integrity/manifest/provider-5" => (200, served.clone()),
        _ => (
            200,
            r#"{"status":"ready","request_id":"provider-5"}"#.into(),
        ),
    });
    let ours = replay_linked(
        &call_sent_as("01a040aa-0000-0000-0000-0000000000b5", "relay-request-5"),
        Provider {
            base_url,
            api_key_env: None,
            models: Vec::new(),
        },
    );
    let coverage = coverage_of(&ours);
    assert!(
        coverage.contains("\"ProviderManifestMissing\":1"),
        "{coverage}"
    );
    assert!(!coverage.contains("ProviderManifestMerged"), "{coverage}");
    assert!(
        !ours["statements"].to_string().contains(&asked),
        "nothing of ours may point into a manifest that was not merged"
    );
}

/// The record names the manifest, and a name that is a dot segment would be a different route.
#[test]
fn a_record_naming_a_dot_segment_is_refused() {
    let (base_url, seen) = gateway(|_, _| (200, r#"{"status":"ready","request_id":".."}"#.into()));
    replay_linked(
        &call_sent_as("01a040aa-0000-0000-0000-0000000000b6", "relay-request-6"),
        Provider {
            base_url,
            api_key_env: None,
            models: Vec::new(),
        },
    );
    let seen = seen.lock().expect("the hits lock");
    assert_eq!(seen.len(), 1, "only the lookup is made: {seen:?}");
}

/// The filter is written against the name the agent asked for, whatever the gateway answered as.
#[test]
fn the_model_filter_matches_the_name_that_was_asked_for() {
    let (base_url, seen) = gateway(|_, _| (200, r#"{"status":"failed"}"#.into()));
    let events: Vec<Event> =
        call_sent_as("01a040aa-0000-0000-0000-0000000000b7", "relay-request-7")
            .into_iter()
            .map(|event| {
                let mut raw = serde_json::to_value(&event).expect("an event serializes");
                if raw["category"] == "llm" && raw["scope_category"] == "end" {
                    raw["category_profile"]["annotated_response"]["model"] =
                        serde_json::json!("served-under-another-name");
                }
                decode_event(&raw.to_string()).expect("and decodes again")
            })
            .collect();
    replay_linked(
        &events,
        Provider {
            base_url,
            api_key_env: None,
            models: vec!["test-model".into()],
        },
    );
    assert_eq!(seen.lock().expect("the hits lock").len(), 1);
}

/// An unreachable gateway costs one failed request, not one per call.
#[test]
fn a_gateway_that_refuses_the_connection_is_not_retried() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let base_url = format!("http://{}", closed.local_addr().expect("an address"));
    drop(closed);

    let session = "01a040aa-0000-0000-0000-0000000000b8";
    let mut events = call_sent_as(session, "relay-request-8");
    events.extend(call_sent_as(session, "relay-request-9").into_iter().skip(1));
    let started = std::time::Instant::now();
    let ours = replay_linked(
        &events,
        Provider {
            base_url,
            api_key_env: None,
            models: Vec::new(),
        },
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert!(coverage_of(&ours).contains("\"ProviderManifestMissing\""));
}

const NOTARY_EXECUTED_ON: &str = "did:key:z6MkexecutedOnNotaryMachine";
const NOTARY_OPERATED_BY: &str = "did:key:z6MkoperatedByNotaryOperator";

/// A notary that signs with a P-256 key, and after the first `signs` signatures refuses each one or,
/// with `then_hang`, accepts the next and never answers.
fn notary(signs: usize, then_hang: bool) -> String {
    notary_counting(signs, then_hang).0
}

/// `notary`, and the number of signature requests it has received.
fn notary_counting(signs: usize, then_hang: bool) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use base64::Engine as _;
    use p256::ecdsa::{Signature, SigningKey, signature::Signer as _};
    use std::io::{Read, Write};

    let key = SigningKey::from_bytes((&[7u8; 32]).into()).expect("a P-256 key");
    let public_key = hex::encode(key.verifying_key().to_encoded_point(true).as_bytes());
    let evidence = base64::engine::general_purpose::STANDARD.encode(b"hardware evidence");
    let registration = serde_json::json!({
        "version": "3",
        "contexts": {},
        "statements": { "urn:cid:notary-identity": { "@id": "urn:cid:notary-identity" } },
        "blobs": { "notary-evidence": evidence },
    })
    .to_string();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let url = format!("http://{}", listener.local_addr().expect("an address"));
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&asked);
    std::thread::spawn(move || {
        let mut signed = 0;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            let body_at = loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break None,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
                if let Some(at) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(at + 4);
                }
            };
            let Some(body_at) = body_at else { continue };
            let head = String::from_utf8_lossy(&request[..body_at]).to_lowercase();
            let length: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .and_then(|length| length.trim().parse().ok())
                .unwrap_or(0);
            while request.len() < body_at + length {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            let path = head.split(' ').nth(1).unwrap_or_default().to_string();
            if path == "/v1/sign" {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            let (status, body) = match path.as_str() {
                "/v1/public_key" => (200, format!(r#"{{"public_key":"{public_key}"}}"#)),
                "/get_dids" => (
                    200,
                    format!(
                        r#"{{"operatedBy":"{NOTARY_OPERATED_BY}","executedOn":"{NOTARY_EXECUTED_ON}"}}"#
                    ),
                ),
                "/v1/did_registration" => (200, registration.clone()),
                "/v1/sign" if signed < signs => {
                    signed += 1;
                    let asked: serde_json::Value =
                        serde_json::from_slice(&request[body_at..]).expect("a JSON body");
                    let data = hex::decode(asked["data"].as_str().expect("data")).expect("hex");
                    let signature: Signature = key.sign(&data);
                    (
                        200,
                        format!(r#"{{"signature":"{}"}}"#, hex::encode(signature.to_bytes())),
                    )
                }
                "/v1/sign" if then_hang => {
                    std::thread::sleep(std::time::Duration::from_secs(60));
                    continue;
                }
                _ => (500, "{}".to_string()),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, asked)
}

/// Every statement of ours has a credential naming it. The notary's own registration is its own.
fn assert_all_signed(manifest: &serde_json::Value) {
    let signed: std::collections::HashSet<_> = of_type(manifest, "CredentialRegistration")
        .map(|statement| statement["credential"]["credentialSubject"]["id"].clone())
        .collect();
    for (id, statement) in manifest["statements"].as_object().expect("statements") {
        if statement["@type"] != "CredentialRegistration" && id != "urn:cid:notary-identity" {
            assert!(
                signed.contains(&serde_json::json!(id)),
                "unsigned: {statement}"
            );
        }
    }
}

/// Replay `events` with sessions signed by `signer`, and return the manifest written.
fn replay_signed(events: &[Event], signer: SignerFactory) -> serde_json::Value {
    let into = TempDir::new().expect("a temp dir");
    let router = Arc::new(Mutex::new(SessionRouter::new()));
    let mailbox = Mailbox::start(
        into.path().to_path_buf(),
        policy(),
        signer,
        forget_with(&router),
        ignore_marks(),
    );
    for event in events {
        let Some(session_id) = router.lock().expect("the router lock").attribute(event) else {
            continue;
        };
        if let Some(lineage) = classify(event) {
            mailbox.send(&session_id, event.timestamp().to_rfc3339(), lineage);
        }
    }
    drop(mailbox);
    let written = written_json(&into);
    assert_eq!(written.len(), 1, "one session, one manifest: {written:?}");
    serde_json::from_slice(&fs::read(&written[0]).expect("it reads")).expect("it is JSON")
}

fn of_type<'a>(
    manifest: &'a serde_json::Value,
    kind: &'a str,
) -> impl Iterator<Item = &'a serde_json::Value> {
    manifest["statements"]
        .as_object()
        .expect("statements")
        .values()
        .filter(move |statement| statement["@type"] == kind)
}

#[test]
fn without_a_notary_each_session_signs_with_a_key_of_its_own() {
    let ours = replay_signed(
        &call_sent_as("01a040aa-0000-0000-0000-0000000000c1", "relay-request-c1"),
        session_factory(None),
    );
    let issuers: std::collections::HashSet<_> = of_type(&ours, "CredentialRegistration")
        .map(|statement| statement["credential"]["issuer"].clone())
        .collect();
    assert_eq!(issuers.len(), 1);
    assert!(
        issuers
            .iter()
            .all(|did| did.as_str().unwrap().starts_with("did:key:z6Mk"))
    );
    assert!(!coverage_of(&ours).contains("NotaryUnavailable"));
}

#[test]
fn a_notary_signs_every_statement_and_its_registration_is_carried() {
    let ours = replay_signed(
        &call_sent_as("01a040aa-0000-0000-0000-0000000000c2", "relay-request-c2"),
        session_factory(Some(notary(usize::MAX, false))),
    );

    let credentials: Vec<_> = of_type(&ours, "CredentialRegistration").collect();
    assert!(!credentials.is_empty());
    for statement in &credentials {
        let issuer = statement["credential"]["issuer"]
            .as_str()
            .expect("an issuer");
        assert!(
            issuer.starts_with("did:key:zDn"),
            "a P-256 notary DID: {issuer}"
        );
        assert_eq!(statement["registeredBy"], issuer);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let credential = credentials[0]["credential"].to_string();
    runtime
        .block_on(integrity::vc::verify_vc(&credential, None))
        .expect("the notary's signature verifies");

    for computation in of_type(&ours, "ComputationRegistration") {
        assert_eq!(computation["executedOn"], NOTARY_EXECUTED_ON);
        assert_eq!(computation["operatedBy"], NOTARY_OPERATED_BY);
    }
    assert!(ours["statements"].get("urn:cid:notary-identity").is_some());
    assert!(ours["blobs"].get("notary-evidence").is_some());
    assert!(!coverage_of(&ours).contains("NotaryUnavailable"));
}

#[test]
fn a_notary_that_cannot_be_reached_falls_back_to_a_key_and_says_so() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let url = format!("http://{}", closed.local_addr().expect("an address"));
    drop(closed);

    for url in [
        url,
        "https://notary.example:8000".to_string(),
        // The signer would sign on port 8000 and at its own fixed path, not at these.
        "http://127.0.0.1".to_string(),
        "http://127.0.0.1:8000/notary".to_string(),
    ] {
        let ours = replay_signed(
            &call_sent_as("01a040aa-0000-0000-0000-0000000000c3", "relay-request-c3"),
            session_factory(Some(url)),
        );
        assert!(coverage_of(&ours).contains("\"NotaryUnavailable\":1"));
        assert!(of_type(&ours, "CredentialRegistration").all(|s| {
            s["credential"]["issuer"]
                .as_str()
                .unwrap()
                .starts_with("did:key:z6Mk")
        }));
    }
}

#[test]
fn a_notary_that_stops_signing_mid_session_still_leaves_a_manifest() {
    let ours = replay_signed(
        &call_sent_as("01a040aa-0000-0000-0000-0000000000c4", "relay-request-c4"),
        session_factory(Some(notary(2, false))),
    );
    let coverage = coverage_of(&ours);
    assert!(coverage.contains("\"NotaryUnavailable\":1"), "{coverage}");
    let issuers: std::collections::HashSet<_> = of_type(&ours, "CredentialRegistration")
        .map(|statement| {
            statement["credential"]["issuer"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        issuers.len(),
        2,
        "the notary, then the fallback key: {issuers:?}"
    );
    assert!(
        ours["statements"].get("urn:cid:notary-identity").is_some(),
        "the notary signed some of it, so its registration stays"
    );
    assert_all_signed(&ours);
}

#[test]
fn a_notary_that_hangs_mid_session_is_given_up_on() {
    let started = std::time::Instant::now();
    let ours = replay_signed(
        &call_sent_as("01a040aa-0000-0000-0000-0000000000c5", "relay-request-c5"),
        session_factory(Some(notary(2, true))),
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "far short of the 60 s the notary holds the signature"
    );
    let coverage = coverage_of(&ours);
    assert!(coverage.contains("\"NotaryUnavailable\":1"), "{coverage}");
}

#[test]
fn a_notary_that_fails_at_the_first_statement_loses_nothing() {
    let events = call_sent_as("01a040aa-0000-0000-0000-0000000000c6", "relay-request-c6");
    let counts = |manifest: &serde_json::Value| -> serde_json::Value {
        let mut coverage: serde_json::Value =
            serde_json::from_str(&coverage_of(manifest)).expect("coverage is JSON");
        let coverage = coverage.as_object_mut().expect("an object");
        coverage.remove("NotaryUnavailable");
        coverage.remove("SigningFailed");
        serde_json::Value::Object(coverage.clone())
    };
    let without = replay_signed(&events, session_factory(None));
    let ours = replay_signed(&events, session_factory(Some(notary(0, false))));
    assert!(coverage_of(&ours).contains("\"NotaryUnavailable\":1"));
    assert_eq!(
        counts(&ours),
        counts(&without),
        "the same things were recorded"
    );
    assert_eq!(
        ours["statements"].as_object().expect("statements").len(),
        without["statements"].as_object().expect("statements").len(),
        "and the same statements, without the registration of a notary that signed none of them"
    );
    assert!(ours["statements"].get("urn:cid:notary-identity").is_none());
    assert_all_signed(&ours);
}

#[test]
fn a_notary_that_fails_at_the_coverage_node_is_reported_in_it() {
    let events = call_sent_as("01a040aa-0000-0000-0000-0000000000c7", "relay-request-c7");
    let (url, asked) = notary_counting(usize::MAX, false);
    replay_signed(&events, session_factory(Some(url)));
    // The final coverage node's data and metadata are the last two signatures asked for. The
    // notary signs everything before them and nothing after.
    let before_coverage = asked.load(std::sync::atomic::Ordering::SeqCst) - 2;

    let ours = replay_signed(
        &events,
        session_factory(Some(notary(before_coverage, false))),
    );
    let coverage = coverage_of(&ours);
    assert!(coverage.contains("\"NotaryUnavailable\":1"), "{coverage}");
    assert!(coverage.contains("\"SigningFailed\":1"), "{coverage}");
    assert_all_signed(&ours);
}

#[test]
fn once_the_notary_fails_no_session_asks_it_again() {
    let (url, asked) = notary_counting(0, false);
    let sessions = session_factory(Some(url));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");

    // Both open before the notary fails.
    let mut first = sessions().expect("a session");
    let mut open = sessions().expect("a session");
    runtime
        .block_on(first.register_entity(serde_json::json!({ "name": "agent" }), None))
        .expect("signed with the fallback key");
    assert!(first.signer_fell_back());

    runtime
        .block_on(open.register_entity(serde_json::json!({ "name": "agent" }), None))
        .expect("signed with the fallback key");
    assert!(open.signer_fell_back());
    assert!(first.signer_registration().is_none() && open.signer_registration().is_none());
    let later = sessions().expect("a session");
    assert!(later.signer_fell_back());
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn the_notary_is_not_contacted_until_a_session_needs_it() {
    // Accepts connections and never answers.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let url = format!("http://{}", silent.local_addr().expect("an address"));
    let started = std::time::Instant::now();
    let _sessions = session_factory(Some(url));
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    drop(silent);
}

#[test]
fn a_notary_signature_that_is_taken_back_does_not_keep_its_registration() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    // The entity is signed by the notary, its metadata is not, and the whole operation is redone
    // with the fallback key: the notary signed nothing that remains.
    let mut session = session_factory(Some(notary(1, false)))().expect("a session");
    runtime
        .block_on(session.register_entity(serde_json::json!({ "name": "agent" }), None))
        .expect("signed with the fallback key");
    assert!(session.signer_fell_back());
    assert!(session.signer_registration().is_none());
}

#[test]
fn a_notary_that_first_fails_while_finishing_leaves_no_registration() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let session = session_factory(Some(notary(0, false)))().expect("a session");
    assert!(
        session.signer_registration().is_some(),
        "held until it is known to be unused"
    );
    let (manifest, registration) = runtime
        .block_on(
            eqty_lineage_nemo_relay::Recorder::new(session, policy())
                .finish_with_signer_registration(None),
        )
        .expect("it finishes on the fallback key");
    assert!(registration.is_none());
    assert!(!manifest.statements.is_empty());
}

/// Coverage without the counters a notary failure adds, for comparing against a run without one.
fn coverage_without_notary_counters(manifest: &serde_json::Value) -> serde_json::Value {
    let mut coverage: serde_json::Value =
        serde_json::from_str(&coverage_of(manifest)).expect("coverage is JSON");
    let counts = coverage.as_object_mut().expect("an object");
    counts.remove("NotaryUnavailable");
    counts.remove("SigningFailed");
    coverage
}

#[test]
fn a_notary_failing_at_any_signature_leaves_a_whole_and_honest_manifest() {
    let events = fixture();
    let (url, asked) = notary_counting(usize::MAX, false);
    let full = replay_signed(&events, session_factory(Some(url)));
    let signatures = asked.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        signatures > 30,
        "enough signatures to fail at: {signatures}"
    );

    // In batches of the machine's cores: each case is a whole session with its own notary, and
    // more at once would slow the timing tests running beside this one.
    let cores = std::thread::available_parallelism().map_or(2, usize::from);
    let positions: Vec<usize> = (0..=signatures).collect();
    for batch in positions.chunks(cores) {
        std::thread::scope(|scope| {
            for &signs in batch {
                let (events, full) = (&events, &full);
                scope.spawn(move || {
                    let ours = replay_signed(events, session_factory(Some(notary(signs, false))));
                    let at = format!("notary failing after {signs} of {signatures} signatures");

                    assert_all_signed(&ours);
                    assert_eq!(
                        coverage_without_notary_counters(&ours),
                        coverage_without_notary_counters(full),
                        "{at}: the same things were recorded"
                    );

                    let notary_signed = of_type(&ours, "CredentialRegistration").any(|statement| {
                        statement["credential"]["issuer"]
                            .as_str()
                            .is_some_and(|issuer| issuer.starts_with("did:key:zDn"))
                    });
                    let registration = ours["statements"].get("urn:cid:notary-identity").is_some();
                    assert_eq!(
                        registration, notary_signed,
                        "{at}: the registration is there exactly when a notary signature is"
                    );

                    let fell_back = coverage_of(&ours).contains("\"NotaryUnavailable\":1");
                    assert_eq!(
                        fell_back,
                        signs < signatures,
                        "{at}: coverage says whether it fell back"
                    );
                });
            }
        });
    }
}
