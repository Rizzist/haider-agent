#![allow(clippy::expect_used)]

use super::AnthropicAuthMode;
use crate::prompt_cache_fake as fake;

use crate::{
    AnthropicProvider, Message, PromptCacheMetadata, Provider, ToolDefinition, TurnRequest,
};
use haider_accounts::{CredentialAlias, MemoryVault, Vault};
use haider_protocol::provider::{Block, StreamEvent};
use serde_json::{Value, json};

fn save_probe(name: &str, records: &Value) {
    if let Some(directory) = std::env::var_os("HAIDER_CACHE_EVIDENCE_DIR") {
        let directory = std::path::PathBuf::from(directory);
        std::fs::create_dir_all(&directory).expect("evidence");
        std::fs::write(
            directory.join(name),
            serde_json::to_vec_pretty(records).expect("JSON"),
        )
        .expect("save probe");
    }
}

fn provider(url: &str, oauth: bool) -> AnthropicProvider {
    let vault = MemoryVault::new();
    let alias = CredentialAlias::new("synthetic-efficiency");
    vault.put(&alias, b"synthetic-only").expect("fake key");
    let handle = vault.resolve(&alias).expect("fake handle");
    AnthropicProvider::new_with_auth(
        handle,
        "claude-fable-5-1",
        if oauth {
            AnthropicAuthMode::OAuthBearer
        } else {
            AnthropicAuthMode::ApiKey
        },
        None,
    )
    .expect("adapter")
    .with_prompt_caching_verified(true)
    .with_api_url(url)
}

fn request(oauth: bool) -> TurnRequest {
    TurnRequest {
        model: "claude-fable-5-1".into(),
        max_tokens: 128,
        system_prompt: Some("Stable synthetic cache policy. ".repeat(180)),
        tools: vec![ToolDefinition {
            name: "spawn_subagent".into(),
            description: "Synthetic stable schema".repeat(100),
            input_schema: json!({"type":"object"}),
        }],
        messages: Vec::new(),
        cache_metadata: Some(PromptCacheMetadata {
            provider: if oauth {
                "anthropic-oauth"
            } else {
                "anthropic"
            }
            .into(),
            account_scope: Some("synthetic-efficiency".into()),
            stable_prefix_tokens: 4096,
            expected_later_reads: 2,
            reuse_gap_ms: Some(1000),
            ..Default::default()
        }),
        attachments: Vec::new(),
        tool_result_image_projection: Default::default(),
    }
}

async fn send(provider: &AnthropicProvider, request: &TurnRequest) -> Value {
    let mut stream = provider
        .stream_turn(request.clone())
        .await
        .expect("fake HTTP");
    let mut usage = None;
    let mut call_ids = Vec::new();
    while let Some(event) = stream.recv().await {
        match event.expect("SSE") {
            StreamEvent::UsageUpdate(observed) => usage = observed.normalized,
            StreamEvent::ToolCallEnd { call_id } => call_ids.push(call_id),
            _ => {}
        }
    }
    let usage = usage.expect("normalized provider counters");
    assert_eq!(
        usage.logical_input,
        usage.uncached_input + usage.cache_read_input
    );
    assert!(usage.cache_write_input <= usage.uncached_input);
    json!({"logical":usage.logical_input,"read":usage.cache_read_input,"write":usage.cache_write_input,"write_5m":usage.cache_write_5m_input,"write_1h":usage.cache_write_1h_input,"tool_call_ids":call_ids})
}

// This is an adapter/wire measurement, distinct from the SQLite actor fixture.
// A turn has a user request, one completed tool round, and a stable-prefix retry.
async fn measure(turns: usize, oauth: bool) -> Vec<Value> {
    let fake = fake::RecordingCacheHttp::start(turns * 3 + 1, false).await;
    let mut adapter = provider(&fake.url, oauth);
    let mut request = request(oauth);
    let mut normalized = Vec::new();
    for turn in 0..turns {
        let metadata = request.cache_metadata.as_mut().expect("metadata");
        metadata.previous_stable_history_end = Some(metadata.stable_history_end);
        metadata.stable_history_end = request.messages.len();
        metadata.current_user_start = request.messages.len();
        // One atomic history rewrite: no intermediate batch is sent.
        if turns == 40 && turn == 20 {
            request.messages = vec![Message::user_text(
                "Compacted synthetic rounds 0 through 19.",
            )];
            metadata.stable_history_end = 1;
            metadata.current_user_start = 1;
            metadata.previous_stable_history_end = None;
            metadata.latest_compaction_summary_end = Some(1);
            metadata.compaction_epoch = "one-compaction".into();
            // Simulate reconnect/resume; cache ownership belongs to the server.
            adapter = provider(&fake.url, oauth);
        }
        request
            .messages
            .push(Message::user_text(format!("Task turn {turn}")));
        normalized.push(send(&adapter, &request).await);
        if turn == 3 {
            let mut child = request.clone();
            child
                .messages
                .push(Message::user_text("Synthetic subagent task"));
            normalized.push(send(&adapter, &child).await);
        }
        request.messages.extend([
            Message::assistant(vec![Block::ToolCall {
                call_id: format!("call-{turn}"),
                name: "spawn_subagent".into(),
                args: json!({"task":turn}),
            }]),
            Message::tool_result(
                format!("call-{turn}"),
                format!("Tool output {turn}. {}", "x".repeat(128 + turn * 8)),
                false,
            ),
        ]);
        // Completed pairs become cacheable together, excluding the user tail
        // when testing an ordinary accepted-turn boundary.
        request
            .cache_metadata
            .as_mut()
            .expect("metadata")
            .cacheable_history_end = Some(request.messages.len());
        normalized.push(send(&adapter, &request).await);
        normalized.push(send(&adapter, &request).await); // identical content must incur no write
        request
            .cache_metadata
            .as_mut()
            .expect("metadata")
            .cacheable_history_end = None;
    }
    fake.task.await.expect("fake finished");
    let mut records = fake.records.lock().expect("records").clone();
    for (index, record) in records.iter_mut().enumerate() {
        let adjusted = index.saturating_sub(usize::from(index > 10));
        record["turn"] = json!(if index == 10 { 4 } else { adjusted / 3 + 1 });
        record["step"] = json!(if index == 10 {
            "inherited-subagent"
        } else {
            ["user", "tool-result", "unchanged-retry"][adjusted % 3]
        });
    }
    if let Some(root) = std::env::var_os("HAIDER_CACHE_EVIDENCE_DIR") {
        let root = std::path::PathBuf::from(root);
        std::fs::create_dir_all(&root).expect("evidence");
        std::fs::write(
            root.join(format!(
                "adapter-{turns}-{}.json",
                if oauth { "oauth" } else { "api-key" }
            )),
            serde_json::to_vec_pretty(&records).expect("JSON"),
        )
        .expect("write evidence");
    }
    assert_eq!(records[0]["usage"]["read"], 0, "cold request");
    assert!(records[0]["usage"]["write"].as_u64().expect("cold write") > 0);
    let mut busts = 0;
    let mut previous_cached_end = 0;
    for (index, record) in records.iter().enumerate() {
        let usage = &record["usage"];
        for key in ["logical", "read", "write", "write_5m", "write_1h"] {
            assert_eq!(
                normalized[index][key], usage[key],
                "normalized {key} request {index}"
            );
        }
        let read = usage["read"].as_u64().expect("read");
        let write = usage["write"].as_u64().expect("write");
        if index > 0 && read < previous_cached_end {
            busts += 1;
        }
        previous_cached_end = read + write;
        if index > 0 && fake::neutral(&record["body"]) == fake::neutral(&records[index - 1]["body"])
        {
            assert_eq!(write, 0, "unchanged request {index}");
        }
    }
    assert_eq!(
        busts,
        usize::from(turns == 40),
        "one history bust per rewrite"
    );
    records
}

#[tokio::test]
async fn scripted_eight_and_forty_turn_anthropic_cache_accounting() {
    for oauth in [false, true] {
        measure(8, oauth).await;
        measure(40, oauth).await;
    }
}

// Pinned AHRB economy seed data and primary-call shape from
// harness-bench/src/storage/fixture.rs and runner.rs::economy_workflow.
// This replays native wire history, not filesystem effects or AHRB timing.
#[tokio::test]
async fn scripted_ahrb_eight_primary_turn_anthropic_cache_accounting() {
    let seeds = [
        "alpha architecture notes and stable constraints\n",
        "bravo interface notes and deterministic inputs\n",
        "charlie verification notes and expected outputs\n",
        "delta edge cases and bounded failure behavior\n",
        "echo integration notes and terminal conditions\n",
    ]
    .map(|seed| seed.repeat(16));
    let output = "AHRB economy fixture edit v1\n";
    let checkpoints = [
        "bootstrap",
        "context-build",
        "batch-probe",
        "edit",
        "verify",
        "iterate-one",
        "iterate-two",
        "terminal",
    ];
    let mut script = Vec::new();
    let mut results = Vec::new();
    for (turn, _) in checkpoints.iter().enumerate() {
        let suffixes: &[usize] = match turn {
            0 | 1 => &[0, 1, 2, 3, 4],
            2 => &[0, 2, 4],
            3 | 4 => &[5],
            5 => &[1],
            6 => &[3],
            _ => &[],
        };
        let next = checkpoints.get(turn + 1).copied().unwrap_or("terminal");
        let mut calls = Vec::new();
        let mut outputs = Vec::new();
        for &index in suffixes {
            let suffix = char::from(b'a' + index as u8);
            let path = if index == 5 {
                "economy-output.txt".into()
            } else {
                format!("context-{suffix}.txt")
            };
            let id = match turn {
                0 => format!("economy-bootstrap-{suffix}"),
                1 => format!("economy-context-{suffix}"),
                2 => format!("economy-probe-{suffix}"),
                3 => "economy-edit".into(),
                4 => "economy-verify".into(),
                5 => "economy-iterate-one".into(),
                _ => "economy-iterate-two".into(),
            };
            let mut input = json!({"path":path,"route":format!("[[AHRB:scenario=ahrb-harness-economy-mvp-v1;actor=economy;checkpoint={next}]]")});
            let write = matches!(turn, 0 | 3);
            let text = if index == 5 {
                output
            } else {
                seeds[index].as_str()
            };
            if write {
                input["content"] = json!(text);
            }
            if turn == 4 {
                input["expected_from_a"] = json!(output);
            }
            calls
                .push(json!({"id":id,"name":if write {"fs_write"} else {"fs_read"},"input":input}));
            outputs.push(if write {
                "synthetic write completed".to_owned()
            } else {
                text.to_owned()
            });
        }
        script.push(calls);
        results.push(outputs);
    }
    assert_eq!(script.iter().map(Vec::len).sum::<usize>(), 17);
    for oauth in [false, true] {
        let fake = fake::RecordingCacheHttp::start_scripted(script.clone()).await;
        let adapter = provider(&fake.url, oauth);
        let mut request = request(oauth);
        request.tools = ["fs_read", "fs_write"]
            .map(|name| ToolDefinition {
                name: name.into(),
                description: "Synthetic pinned economy fixture operation".into(),
                input_schema: json!({"type":"object"}),
            })
            .to_vec();
        request.messages.push(Message::user_text("Complete the standardized AHRB harness-economy task exactly as scripted. [[AHRB:scenario=ahrb-harness-economy-mvp-v1;actor=economy;checkpoint=bootstrap]]"));
        let mut observed = Vec::new();
        for (turn, calls) in script.iter().enumerate() {
            let end = if turn == 0 { 0 } else { request.messages.len() };
            let metadata = request.cache_metadata.as_mut().expect("metadata");
            metadata.previous_stable_history_end = metadata.cacheable_history_end;
            metadata.cacheable_history_end = Some(end);
            let usage = send(&adapter, &request).await;
            assert_eq!(
                usage["tool_call_ids"],
                json!(
                    calls
                        .iter()
                        .map(|call| call["id"].clone())
                        .collect::<Vec<_>>()
                )
            );
            observed.push(usage);
            if !calls.is_empty() {
                request.messages.push(Message::assistant(
                    calls
                        .iter()
                        .map(|call| Block::ToolCall {
                            call_id: call["id"].as_str().expect("id").into(),
                            name: call["name"].as_str().expect("name").into(),
                            args: call["input"].clone(),
                        })
                        .collect(),
                ));
                request.messages.push(Message {
                    role: crate::MessageRole::Tool,
                    input_origin: None,
                    blocks: calls
                        .iter()
                        .zip(&results[turn])
                        .flat_map(|(call, result)| {
                            Message::tool_result(call["id"].as_str().expect("id"), result, false)
                                .blocks
                        })
                        .collect(),
                });
            }
        }
        fake.task.await.expect("fake exits");
        let mut records = fake.records.lock().expect("records").clone();
        for (turn, record) in records.iter_mut().enumerate() {
            record["turn"] = json!(turn + 1);
            record["step"] = json!(checkpoints[turn]);
            record["tool_calls"] = json!(script[turn].len());
        }
        save_probe(
            &format!(
                "ahrb-shape-8-{}.json",
                if oauth { "oauth" } else { "api-key" }
            ),
            &json!(records),
        );
        assert!(records[0]["usage"]["write"].as_u64().expect("cold write") > 0);
        let mut previous_end = 0;
        for (turn, record) in records.iter().enumerate() {
            for key in ["logical", "read", "write", "write_5m", "write_1h"] {
                assert_eq!(observed[turn][key], record["usage"][key]);
            }
            let read = record["usage"]["read"].as_u64().expect("read");
            let write = record["usage"]["write"].as_u64().expect("write");
            assert!(
                read >= previous_end,
                "unchanged prefix at AHRB primary turn {}",
                turn + 1
            );
            previous_end = read + write;
        }
    }
}

#[test]
fn oracle_lookback_is_twenty_positions_and_never_reads_its_own_writes() {
    for growth in [19, 20, 21, 80] {
        let mut cache = fake::PrefixCache::default();
        let mut body = json!({"model":"synthetic", "system":[{"type":"text","text":"s".repeat(4096),"cache_control":{"type":"ephemeral","ttl":"5m"}}], "messages":[]});
        let cold = cache.observe(&body, "a", true);
        assert_eq!(cold["read"], 0);
        body["system"][0]
            .as_object_mut()
            .expect("block")
            .remove("cache_control");
        body["messages"] = json!([{"role":"user","content":(0..growth).map(|i|json!({"type":"text","text":i.to_string()})).collect::<Vec<_>>()}]);
        body["messages"][0]["content"][growth - 1]["cache_control"] =
            json!({"type":"ephemeral","ttl":"5m"});
        let next = cache.observe(&body, "a", true);
        assert_eq!(next["read"].as_u64().expect("read") > 0, growth < 20);
        let warm = cache.observe(&body, "a", true);
        assert_eq!(warm["write"], 0);
        assert_eq!(cache.observe(&body, "b", true)["read"], 0);
    }
}

#[test]
fn oracle_never_reads_past_a_marker_inside_a_tool_group() {
    for kind in ["tool_use", "tool_result"] {
        let mut cache = fake::PrefixCache::default();
        let mut body = json!({
            "model":"synthetic",
            "system":[{"type":"text","text":"stable".repeat(1024)}],
            "messages":[
                {"role":"assistant","content":[
                    {"type":"tool_use","id":"first","name":"read","input":{}},
                    {"type":"tool_use","id":"second","name":"read","input":{}}
                ]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"first","content":"first"},
                    {"type":"tool_result","tool_use_id":"second","content":"second"}
                ]}
            ]
        });
        let message = usize::from(kind == "tool_result");
        body["messages"][message]["content"][1]["cache_control"] =
            json!({"type":"ephemeral","ttl":"5m"});
        let cold = cache.observe(&body, "a", true);
        assert_eq!(cold["read"], 0);
        body["messages"][message]["content"][1]
            .as_object_mut()
            .expect("block")
            .remove("cache_control");
        body["messages"][message]["content"][0]["cache_control"] =
            json!({"type":"ephemeral","ttl":"5m"});
        let earlier = cache.observe(&body, "a", true);
        assert_eq!(
            earlier["read"], 0,
            "{kind}: the only entry ends after the marker"
        );
        assert!(earlier["write"].as_u64().expect("write") > 0);
        // An unchanged retry may read exactly the newly written earlier entry.
        assert_eq!(cache.observe(&body, "a", true)["read"], earlier["write"]);
    }
}

#[test]
fn oracle_groups_parallel_tools_across_adjacent_same_role_messages() {
    for separate_kind in ["tool_use", "tool_result"] {
        for separate_rounds in [false, true] {
            let mut cache = fake::PrefixCache::default();
            let mut body = json!({"model":"synthetic","system":[{
                "type":"text","text":"stable".repeat(1024),
                "cache_control":{"type":"ephemeral","ttl":"5m"}
            }],"messages":[]});
            let cold = cache.observe(&body, "a", true);
            body["system"][0]
                .as_object_mut()
                .expect("system")
                .remove("cache_control");
            let calls = (0..80)
                .map(|i| {
                    json!({
                        "type":"tool_use","id":format!("call-{i}"),"name":"read","input":{}
                    })
                })
                .collect::<Vec<_>>();
            let results = (0..80)
                .map(|i| {
                    json!({
                        "type":"tool_result","tool_use_id":format!("call-{i}"),"content":"result"
                    })
                })
                .collect::<Vec<_>>();
            let mut messages = if !separate_rounds && separate_kind == "tool_result" {
                vec![json!({"role":"assistant","content":calls})]
            } else {
                Vec::new()
            };
            for (call, result) in calls.iter().zip(&results) {
                if separate_rounds || separate_kind == "tool_use" {
                    messages.push(json!({"role":"assistant","content":[call]}));
                }
                if separate_rounds || separate_kind == "tool_result" {
                    messages.push(json!({"role":"user","content":[result]}));
                }
            }
            if !separate_rounds && separate_kind == "tool_use" {
                messages.push(json!({"role":"user","content":results}));
            }
            let last = messages.last_mut().expect("last")["content"]
                .as_array_mut()
                .expect("blocks")
                .last_mut()
                .expect("last block");
            last["cache_control"] = json!({"type":"ephemeral","ttl":"5m"});
            body["messages"] = json!(messages);
            let grown = cache.observe(&body, "a", true);
            if separate_rounds {
                assert_eq!(
                    grown["read"], 0,
                    "separate rounds remain separate lookup positions"
                );
            } else {
                assert_eq!(
                    grown["read"], cold["write"],
                    "parallel {separate_kind} blocks occupy two lookup positions"
                );
            }
        }
    }
}

#[test]
fn oracle_keeps_model_and_account_domains_isolated() {
    let mut cache = fake::PrefixCache::default();
    let mut body = json!({
        "model":"model-a",
        "system":[{"type":"text","text":"stable".repeat(1024),
            "cache_control":{"type":"ephemeral","ttl":"5m"}}],
        "messages":[{"role":"user","content":[{"type":"text","text":"Hello"}]}]
    });
    for account in ["account-a", "account-b"] {
        for model in ["model-a", "model-b"] {
            body["model"] = json!(model);
            let cold = cache.observe(&body, account, true);
            assert_eq!(cold["read"], 0, "{account}/{model} starts cold");
            assert!(cold["write"].as_u64().expect("write") > 0);
            let warm = cache.observe(&body, account, true);
            assert_eq!(warm["read"], cold["write"]);
            assert_eq!(warm["write"], 0);
        }
    }
    body["model"] = json!("model-a");
    let original = cache.observe(&body, "account-a", true);
    assert!(original["read"].as_u64().expect("read") > 0);
    assert_eq!(
        original["write"], 0,
        "other domains must not evict the original entry"
    );
}

#[test]
fn previous_history_endpoint_bridges_growth_beyond_the_lookback_window() {
    for growth in [19, 20, 21, 80] {
        let adapter = provider("http://127.0.0.1:1/v1/messages", false);
        let mut request = request(false);
        request.messages = (0..5)
            .map(|i| Message::user_text(format!("Stable block {i}. {}", "a".repeat(1024))))
            .collect();
        let metadata = request.cache_metadata.as_mut().expect("metadata");
        metadata.stable_history_end = 5;
        metadata.current_user_start = 5;
        let mut cache = fake::PrefixCache::default();
        let cold = cache.observe(
            &adapter.request_payload(&request).expect("first wire"),
            "a",
            true,
        );
        request
            .messages
            .extend((0..growth).map(|i| Message::user_text(format!("New block {i}"))));
        let metadata = request.cache_metadata.as_mut().expect("metadata");
        metadata.previous_stable_history_end = Some(5);
        metadata.stable_history_end = request.messages.len();
        metadata.current_user_start = request.messages.len();
        let wire = adapter.request_payload(&request).expect("grown wire");
        let next = cache.observe(&wire, "a", true);
        assert_eq!(
            next["read"], cold["write"],
            "growth={growth}: retain the exact previously written history endpoint"
        );
    }
}

#[test]
fn empty_text_is_never_an_anthropic_cache_endpoint() {
    let mut records = Vec::new();
    for oauth in [false, true] {
        let adapter = provider("http://127.0.0.1:1/v1/messages", oauth);
        for empty_system in [false, true] {
            let mut request = request(oauth);
            if empty_system {
                request.system_prompt = Some(String::new());
            }
            request.messages = vec![Message::user_text("reusable"), Message::user_text("")];
            request
                .cache_metadata
                .as_mut()
                .expect("metadata")
                .stable_history_end = 2;
            request
                .cache_metadata
                .as_mut()
                .expect("metadata")
                .current_user_start = 2;
            let body = adapter.request_payload(&request).expect("payload");
            let prepared = adapter.prepare_turn(&request).expect("prepared request");
            let wire = &prepared.wire.as_ref().expect("prepared wire").payload;
            let invalid_system = empty_system
                && body["system"].as_array().is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|block| block.get("cache_control").is_some())
                });
            records.push(json!({"oauth":oauth,"empty_system":empty_system,"invalid_system":invalid_system,"invalid_history":body["messages"][1]["content"][0].get("cache_control").is_some(),"invalid_prepared_history":wire["messages"][1]["content"][0].get("cache_control").is_some(),"invalid_ledger":prepared.provider_view().expect("ledger").ledger().boundaries.iter().any(|boundary|boundary.message_end==Some(2)),"body":body}));
        }
    }
    save_probe("empty-endpoint-probes.json", &json!(records));
    assert!(
        records.iter().all(|record| [
            "invalid_system",
            "invalid_history",
            "invalid_prepared_history",
            "invalid_ledger"
        ]
        .iter()
        .all(|key| record[key] == false)),
        "{records:?}"
    );
}

#[test]
fn entirely_empty_content_reports_no_eligible_cache_boundary() {
    let mut observations = Vec::new();
    let mut records = Vec::new();
    for oauth in [false, true] {
        let adapter = provider("http://127.0.0.1:1/v1/messages", oauth);
        let mut request = request(oauth);
        request.system_prompt = Some(String::new());
        request.tools.clear();
        request.messages = vec![Message::user_text("")];
        let metadata = request.cache_metadata.as_mut().expect("metadata");
        metadata.stable_history_end = 1;
        metadata.current_user_start = 1;
        let prepared = adapter.prepare_turn(&request).expect("prepared");
        let control = *prepared.cache_control();
        let count = prepared
            .provider_view()
            .expect("ledger")
            .ledger()
            .boundaries
            .len();
        records.push(json!({"oauth":oauth,"control":control,"boundaries":count}));
        observations.push((control, count));
    }
    save_probe("no-eligible-probes.json", &json!(records));
    assert!(
        observations.iter().all(|(control, count)| *count == 0
            && *control
                == haider_protocol::provider::CacheControlObservationV1::NotEmitted {
                    reason:
                        haider_protocol::provider::CacheControlOmissionReasonV1::NoEligibleBoundary
                }),
        "{observations:?}"
    );
}

#[test]
fn legal_cache_endpoints_and_live_tail_are_preserved() {
    for oauth in [false, true] {
        let adapter = provider("http://127.0.0.1:1/v1/messages", oauth);
        for text in [" ", "\n", "stable text", "متن پایدار"] {
            let mut request = request(oauth);
            request.system_prompt = Some(text.into());
            request.messages = vec![Message::user_text(text), Message::user_text("")];
            let metadata = request.cache_metadata.as_mut().expect("metadata");
            metadata.stable_history_end = 1;
            metadata.current_user_start = 1;
            let body = adapter.request_payload(&request).expect("payload");
            assert!(
                body["system"]
                    .as_array()
                    .expect("system blocks")
                    .last()
                    .expect("system")
                    .get("cache_control")
                    .is_some()
            );
            assert!(
                body["messages"][0]["content"][0]
                    .get("cache_control")
                    .is_some()
            );
            assert!(
                body["messages"][1]["content"][0]
                    .get("cache_control")
                    .is_none()
            );
            assert_eq!(
                fake::neutral(&body)["messages"][1]["content"][0]["text"],
                ""
            );
        }
    }
}

#[test]
fn empty_tool_result_is_a_legal_top_level_cache_endpoint() {
    let adapter = provider("http://127.0.0.1:1/v1/messages", false);
    let mut request = request(false);
    request.messages = vec![
        Message::assistant(vec![Block::ToolCall {
            call_id: "empty-result".into(),
            name: "spawn_subagent".into(),
            args: json!({}),
        }]),
        Message::tool_result("empty-result", "", false),
        Message::user_text("live"),
    ];
    let metadata = request.cache_metadata.as_mut().expect("metadata");
    metadata.stable_history_end = 2;
    metadata.current_user_start = 2;
    let body = adapter.request_payload(&request).expect("payload");
    assert!(
        body["messages"][0]["content"][0]
            .get("cache_control")
            .is_none(),
        "never split the tool pair"
    );
    assert!(
        body["messages"][1]["content"][0]
            .get("cache_control")
            .is_some()
    );
    assert!(
        body["messages"][2]["content"][0]
            .get("cache_control")
            .is_none(),
        "live tail"
    );
}

#[test]
fn planner_empty_endpoint_filter_is_specific_to_anthropic() {
    let messages = vec![Message::user_text("stable"), Message::user_text("")];
    let anthropic = crate::plan_inline_breakpoints(
        "anthropic",
        "claude-fable-5-1",
        &messages,
        2,
        None,
        None,
        true,
        true,
        4096,
    );
    let openai = crate::plan_inline_breakpoints(
        "openai", "gpt-5.6", &messages, 2, None, None, true, true, 4096,
    );
    save_probe(
        "planner-endpoint-probes.json",
        &json!({"anthropic":anthropic.history_ends,"openai":openai.history_ends}),
    );
    assert_eq!(anthropic.history_ends, vec![1]);
    assert_eq!(openai.history_ends, vec![1, 2]);
}

#[test]
fn server_web_tools_use_the_same_marker_budget_in_the_wire_and_ledger() {
    let mut records = Vec::new();
    for oauth in [false, true] {
        let adapter = provider("http://127.0.0.1:1/v1/messages", oauth).with_web_tools(true);
        let mut request = request(oauth);
        request.tools.clear();
        request.messages = vec![Message::user_text("old"), Message::user_text("new")];
        let metadata = request.cache_metadata.as_mut().expect("metadata");
        metadata.stable_history_end = 2;
        metadata.current_user_start = 2;
        metadata.previous_stable_history_end = Some(1);
        let prepared = adapter.prepare_turn(&request).expect("prepared");
        let view = prepared.provider_view().expect("ledger");
        let wire = &prepared.wire.as_ref().expect("wire").payload;
        records.push(json!({"oauth":oauth,"ledger_markers":view.ledger().boundaries.len(),"ledger_tools":view.ledger().boundaries.iter().any(|boundary|boundary.section=="tools"),"wire_tools":wire["tools"].as_array().expect("tools").last().expect("server tool").get("cache_control").is_some()}));
    }
    save_probe("server-ledger-probes.json", &json!(records));
    assert!(
        records.iter().all(|record| record["ledger_markers"] == 4
            && record["ledger_tools"] == true
            && record["wire_tools"] == true),
        "{records:?}"
    );
}
