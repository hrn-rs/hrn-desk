//! Offline fleet for `--mock`: a director, two workspaces with a sub-director and sessions
//! each, one structured tab per priority bucket, and a replayable event script.

use serde_json::json;

use crate::client::ArtifactBody;
use crate::protocol::{TabDto, TabEventEnvelope, WorkspaceDto};

pub const NOW_MS: u64 = 1_765_400_000_000;

fn ws(id: &str, index: usize, name: &str, branch: &str) -> WorkspaceDto {
    WorkspaceDto {
        id: id.into(),
        index,
        name: name.into(),
        cwd: format!("C:/work/{name}"),
        git_branch: Some(branch.into()),
        created_at_ms: NOW_MS - 86_400_000,
        updated_at_ms: NOW_MS,
    }
}

fn tab(value: serde_json::Value) -> TabDto {
    serde_json::from_value(value).expect("mock tab is valid")
}

/// What a current daemon advertises on `/v1/health`.
pub fn capabilities() -> Vec<String> {
    [
        "file_diff",
        "tool_duration",
        "tool_status",
        "pty_jsonl_transcript",
        "artifacts",
        "tab_events_sse",
        "context_window",
    ]
    .map(str::to_owned)
    .to_vec()
}

pub fn workspaces() -> Vec<WorkspaceDto> {
    vec![
        ws("ws_core", 0, "kernel", "w5/desk"),
        ws("ws_web", 1, "atlas-web", "main"),
        ws("ws_ops", 2, "infra", "main"),
    ]
}

/// Long synthetic chat for stress-testing the transcript list.
fn long_history(entries: usize) -> serde_json::Value {
    let para = "Проверил очередь задач и логи планировщика: узел ждёт ресурс дольше лимита, потому что \
        счётчик занятых слотов не уменьшается после отмены. Исправление в двух местах, тесты зелёные, \
        осталось прогнать полный набор и посмотреть на регрессию по времени.";
    let items: Vec<serde_json::Value> = (0..entries)
        .map(|i| {
            let (role, text) = match i % 3 {
                0 => ("user", format!("Вопрос {i}: что с планировщиком и почему узел висит так долго?\nИ второй строкой уточнение.")),
                1 => ("assistant", format!("{para}\n\n- пункт первый: {para}\n- пункт второй, короткий\n\n```\ncargo test -p kernel sched::{i}\n```\n\nИтог {i}.")),
                _ => ("system", format!("[notify] update {i}:\n- tab_{i} finished: {para}\nInspect with hrn mux screen.")),
            };
            json!({"role": role, "text": text, "timestamp_ms": NOW_MS})
        })
        .collect();
    serde_json::Value::Array(items)
}

pub fn tabs() -> Vec<TabDto> {
    let structured = |protocol: &str| json!({"kind": "structured", "protocol": protocol});
    let caps = json!({"structured": true, "streaming_thinking": true, "tool_approvals": true,
        "fork": true, "rewind": true, "compact": true, "switch_to_pty": true});
    vec![
        tab(
            json!({"id": "tab_dir", "index": 0, "title": "Director", "driver": "claude",
            "transport": structured("claude_stream_json"), "capabilities": caps,
            "cwd": "C:/work", "pane_id": "", "is_conductor": true, "role": "director",
            "status": "idle", "model": "claude-opus-5-5", "last_seq": 0,
            "cols": 120, "rows": 40, "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_core_sd", "index": 1, "workspace_id": "ws_core",
            "title": "kernel lead", "driver": "hrn", "transport": structured("hrn_acp"),
            "capabilities": caps, "cwd": "C:/work/kernel", "pane_id": "", "role": "subdirector",
            "status": "working", "model": "claude-sonnet-5-5", "cols": 120, "rows": 40,
            "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_core_dag", "index": 2, "workspace_id": "ws_core",
            "title": "dag scheduler", "driver": "codex", "transport": structured("codex_app_server"),
            "capabilities": caps, "cwd": "C:/work/kernel", "pane_id": "", "role": "session",
            "status": "waiting_input", "attention": "approval", "pending_approvals": 1,
            "model": "gpt-5.5-codex", "cols": 120, "rows": 40,
            "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_core_shell", "index": 3, "workspace_id": "ws_core",
            "title": "cargo watch", "driver": "shell", "cwd": "C:/work/kernel",
            "pane_id": "pane_mock_1", "role": "session", "status": "working",
            "cols": 120, "rows": 32, "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_web_sd", "index": 4, "workspace_id": "ws_web",
            "title": "web lead", "driver": "claude", "transport": structured("claude_stream_json"),
            "capabilities": caps, "cwd": "C:/work/atlas-web", "pane_id": "",
            "role": "subdirector", "status": "idle", "turn_done_at_ms": NOW_MS + 1,
            "cols": 120, "rows": 40, "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_web_e2e", "index": 5, "workspace_id": "ws_web",
            "title": "e2e flake", "driver": "agy", "transport": structured("agy_acp"),
            "capabilities": caps, "cwd": "C:/work/atlas-web", "pane_id": "", "role": "session",
            "status": "error", "attention": "error", "cols": 120, "rows": 40,
            "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_ops_log", "index": 7, "workspace_id": "ws_ops",
            "title": "long transcript", "driver": "claude", "cwd": "C:/work/infra",
            "pane_id": "pane_mock_3", "role": "session", "status": "idle",
            "chat_history": long_history(120),
            "cols": 120, "rows": 32, "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_ops_tf", "index": 6, "workspace_id": "ws_ops",
            "title": "terraform plan", "driver": "claude", "cwd": "C:/work/infra",
            "pane_id": "pane_mock_2", "role": "session", "status": "idle",
            "chat_history": [
                {"role": "user", "text": "plan the staging diff", "timestamp_ms": NOW_MS},
                {"role": "assistant", "text": "3 to add, 1 to change, 0 to destroy.", "timestamp_ms": NOW_MS},
                {"role": "user", "text": "Why is the NAT gateway recreated? That will drop egress for every worker in the cluster and I need a clear explanation of the blast radius before anything happens, including which services retry and which do not.", "timestamp_ms": NOW_MS},
                {"role": "assistant", "text": "Plan for staging is ready. Summary of the drift, grouped by module so it is easy to review before apply:\n\n- **network:** the NAT gateway in eu-central-1b is recreated because `subnet_id` moved to the shared VPC; this causes a 40 second egress gap for the workers, schedule it inside the maintenance window\n- **iam:** `aws_iam_role.ci` and `aws_iam_policy.ci` are new; the policy grants `s3:PutObject` on `arn:aws:s3:::atlas-assets-staging/*` only\n- **edge:** `aws_lambda_function.edge` changes runtime from nodejs18.x to nodejs22.x and memory from 256 to 512 MB\n\nVery long unbreakable token to test wrapping: C:/work/infra/modules/network/very/deep/path/that/keeps/going/and/going/main.tf\n\n```\nterraform apply -target=module.iam\nterraform apply\n```\n\nNothing is destroyed. Say the word and I will apply the IAM module first.", "timestamp_ms": NOW_MS},
                {"role": "user", "text": "ok apply iam only", "timestamp_ms": NOW_MS},
                {"role": "assistant", "text": "Plan for staging is ready. Summary of the drift, grouped by module so it is easy to review before apply:\n\n- **network:** the NAT gateway in eu-central-1b is recreated because `subnet_id` moved to the shared VPC; this causes a 40 second egress gap for the workers, schedule it inside the maintenance window\n- **iam:** `aws_iam_role.ci` and `aws_iam_policy.ci` are new; the policy grants `s3:PutObject` on `arn:aws:s3:::atlas-assets-staging/*` only\n- **edge:** `aws_lambda_function.edge` changes runtime from nodejs18.x to nodejs22.x and memory from 256 to 512 MB\n\nVery long unbreakable token to test wrapping: C:/work/infra/modules/network/very/deep/path/that/keeps/going/and/going/main.tf\n\n```\nterraform apply -target=module.iam\nterraform apply\n```\n\nNothing is destroyed. Say the word and I will apply the IAM module first.", "timestamp_ms": NOW_MS}
            ],
            "cols": 120, "rows": 32, "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
        tab(
            json!({"id": "tab_ops_pty", "index": 8, "workspace_id": "ws_ops",
            "title": "claude pty", "driver": "claude", "cwd": "C:/work/infra",
            "pane_id": "pane_mock_4", "role": "session", "status": "idle",
            "model": "claude-opus-5-5", "cols": 120, "rows": 32,
            "created_at_ms": NOW_MS, "updated_at_ms": NOW_MS}),
        ),
    ]
}

/// Full bodies behind the `ArtifactRef`s in the mock scripts.
pub fn artifact(tab_id: &str, artifact_id: &str) -> Option<ArtifactBody> {
    let (mime, text) = match (tab_id, artifact_id) {
        ("tab_web_sd", "art_tsc_1") => {
            let mut text = String::new();
            for i in 1..=400 {
                text.push_str(&format!(
                    "src/routes/page_{i:03}.tsx: checked {} symbols\n",
                    i * 7
                ));
            }
            text.push_str("Found 0 errors.\n");
            ("text/plain", text)
        }
        ("tab_web_sd", "art_diff_1") => {
            let mut text =
                String::from("--- a/src/router.ts\n+++ b/src/router.ts\n@@ -1,17 +1,42 @@\n");
            for i in 0..17 {
                text.push_str(&format!(
                    "-import {{ route{i} }} from './legacy/route{i}';\n"
                ));
            }
            for i in 0..42 {
                text.push_str(&format!(
                    "+export const route{i} = lazy(() => import('./routes/r{i}'));\n"
                ));
            }
            ("text/x-diff", text)
        }
        _ => return None,
    };
    Some(ArtifactBody {
        mime: mime.into(),
        bytes: text.len(),
        text,
        truncated: false,
    })
}

/// Persisted history plus a live tail for each structured mock tab.
pub fn tab_script(tab_id: &str) -> Vec<TabEventEnvelope> {
    let raw = match tab_id {
        "tab_core_dag" => DAG_SCRIPT,
        "tab_core_sd" | "tab_dir" => LEAD_SCRIPT,
        "tab_web_sd" => DONE_SCRIPT,
        "tab_web_e2e" => ERROR_SCRIPT,
        "tab_ops_pty" => PTY_SCRIPT,
        _ => return Vec::new(),
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let mut value: serde_json::Value = serde_json::from_str(line).expect("mock line");
            value["tab_id"] = json!(tab_id);
            value["timestamp_ms"] = json!(NOW_MS);
            serde_json::from_value(value).expect("mock envelope")
        })
        .collect()
}

/// Bytes a mock terminal shows: a short colored cargo session.
pub fn pane_bytes(pane_id: &str) -> Vec<u8> {
    let body = match pane_id {
        "pane_mock_2" => {
            "\x1b[1m$ terraform plan\x1b[0m\r\n\r\n  \x1b[32m+\x1b[0m aws_s3_bucket.assets\r\n  \x1b[32m+\x1b[0m aws_iam_role.ci\r\n  \x1b[32m+\x1b[0m aws_iam_policy.ci\r\n  \x1b[33m~\x1b[0m aws_lambda_function.edge\r\n\r\nPlan: 3 to add, 1 to change, 0 to destroy.\r\n$ "
        }
        _ => {
            "\x1b[1m$ cargo watch -x test\x1b[0m\r\n\x1b[32m   Compiling\x1b[0m hrn-kernel v0.4.0\r\n\x1b[32m    Finished\x1b[0m `test` profile in 4.21s\r\n\x1b[32m     Running\x1b[0m unittests src/lib.rs\r\n\r\nrunning 42 tests\r\ntest dag::tests::topo_order ... \x1b[32mok\x1b[0m\r\ntest dag::tests::cycle_rejected ... \x1b[32mok\x1b[0m\r\ntest sched::tests::fair_share ... \x1b[31mFAILED\x1b[0m\r\n\r\ntest result: \x1b[31mFAILED\x1b[0m. 41 passed; 1 failed\r\n\x1b[2m[watching for changes]\x1b[0m\r\n"
        }
    };
    body.as_bytes().to_vec()
}

const DAG_SCRIPT: &str = r#"
{"seq":1,"generation":1,"turn_id":"t1","event":{"type":"turn_start","turn_id":"t1","user_text":"Make the DAG scheduler respect per-node concurrency caps."}}
{"seq":0,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"thinking_delta","delta":"The cap lives on NodeSpec but the ready queue ignores it. "}}
{"seq":0,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"thinking_delta","delta":"Count running per node kind before dispatch."}}
{"seq":2,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"assistant_message","text":"Reading the scheduler and the node spec first.","thinking":"The cap lives on NodeSpec but the ready queue ignores it. Count running per node kind before dispatch."}}
{"seq":3,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_start","call_id":"c1","name":"read_file","arguments":"{\"path\":\"crates/kernel/src/dag.rs\"}"}}
{"seq":4,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_start","call_id":"c2","name":"read_file","arguments":"{\"path\":\"crates/kernel/src/sched.rs\"}"}}
{"seq":5,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_start","call_id":"c3","name":"grep","arguments":"{\"pattern\":\"max_concurrency\"}"}}
{"seq":6,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_done","call_id":"c1","name":"read_file","output":"412 lines","is_error":false,"duration_ms":4}}
{"seq":7,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_done","call_id":"c2","name":"read_file","output":"236 lines","is_error":false,"duration_ms":3}}
{"seq":8,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_done","call_id":"c3","name":"grep","output":"3 matches","is_error":false,"duration_ms":11}}
{"seq":9,"generation":1,"turn_id":"t1","step_id":"s3","event":{"type":"tool_start","call_id":"c4","name":"shell","arguments":"{\"command\":\"cargo test -p hrn-kernel sched\"}"}}
{"seq":0,"generation":1,"turn_id":"t1","step_id":"s3","event":{"type":"tool_delta","call_id":"c4","delta":"   Compiling hrn-kernel v0.4.0\n"}}
{"seq":0,"generation":1,"turn_id":"t1","step_id":"s3","event":{"type":"tool_delta","call_id":"c4","delta":"running 6 tests\ntest sched::fair_share ... FAILED\n"}}
{"seq":10,"generation":1,"turn_id":"t1","step_id":"s3","event":{"type":"tool_done","call_id":"c4","name":"shell","output":"   Compiling hrn-kernel v0.4.0\nrunning 6 tests\ntest sched::fair_share ... FAILED\ntest result: FAILED. 5 passed; 1 failed","is_error":true,"duration_ms":8120,"exit_code":101}}
{"seq":11,"generation":1,"turn_id":"t1","step_id":"s4","event":{"type":"file_diff","call_id":"c5","path":"crates/kernel/src/sched.rs","state":"proposed","unified_diff":"@@ -88,9 +88,14 @@ impl Scheduler {\n     fn next_ready(&mut self) -> Option<NodeId> {\n-        self.ready.pop_front()\n+        let pos = self.ready.iter().position(|id| {\n+            let spec = &self.dag[*id];\n+            let running = self.running.get(&spec.kind).copied().unwrap_or(0);\n+            spec.max_concurrency.is_none_or(|cap| running < cap)\n+        })?;\n+        self.ready.remove(pos)\n     }\n \n     fn dispatch(&mut self, id: NodeId) {\n-        self.inflight += 1;\n+        *self.running.entry(self.dag[id].kind).or_default() += 1;"}}
{"seq":12,"generation":1,"turn_id":"t1","step_id":"s4","event":{"type":"approval_requested","request":{"id":"ap_1","session_id":"sess_1","call_id":"c5","tool_name":"apply_patch","summary":"Edit crates/kernel/src/sched.rs (+6 -2)","targets":["crates/kernel/src/sched.rs"],"choices":["once","file","tool_session"],"tier":"write","expires_at_ms":1765400090000}}}
"#;

const LEAD_SCRIPT: &str = r#"
{"seq":1,"generation":1,"turn_id":"t1","event":{"type":"turn_start","turn_id":"t1","user_text":"Status of W5 across the kernel workspace?"}}
{"seq":2,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"todos_updated","phases":[{"name":"W5","tasks":[{"content":"Scheduler caps","status":"in_progress"},{"content":"Event replay after_seq","status":"completed"},{"content":"Approval tray wiring","status":"pending"}]}]}}
{"seq":3,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"subagent_activity","sub_id":"sub_a","role":"reviewer","status":"running","tier":"tier_b","summary":"Reviewing sched.rs diff"}}
{"seq":4,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"subagent_activity","sub_id":"sub_b","role":"tester","status":"completed","tier":"tier_c","summary":"replay suite green (38/38)"}}
{"seq":0,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"text_delta","delta":"Two of three W5 items are moving. The scheduler cap patch waits for your approval in "}}
{"seq":0,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"text_delta","delta":"dag scheduler; replay is done and green."}}
"#;

const DONE_SCRIPT: &str = r#"
{"seq":1,"generation":1,"turn_id":"t1","event":{"type":"turn_start","turn_id":"t1","user_text":"Bump the router and fix the type errors."}}
{"seq":2,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"tool_start","call_id":"c1","name":"shell","arguments":"{\"command\":\"pnpm tsc --noEmit\"}"}}
{"seq":3,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"tool_update","call_id":"c1","status":"running","title":"pnpm tsc --noEmit","kind":"execute"}}
{"seq":4,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"tool_done","call_id":"c1","name":"shell","output":"src/routes/page_399.tsx: checked 2793 symbols\nsrc/routes/page_400.tsx: checked 2800 symbols\nFound 0 errors.","is_error":false,"duration_ms":5310,"exit_code":0,"artifact":{"id":"art_tsc_1","bytes":18259,"mime":"text/plain"}}}
{"seq":5,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_start","call_id":"c2","name":"Edit","arguments":"{\"file_path\":\"C:/work/atlas-web/src/router.ts\"}"}}
{"seq":6,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_update","call_id":"c2","status":"pending","title":"Edit src/router.ts","kind":"edit"}}
{"seq":7,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"file_diff","call_id":"c2","path":"C:/work/atlas-web/src/router.ts","state":"applied","unified_diff":"@@ -1,17 +1,42 @@\n-import { route0 } from './legacy/route0';\n-import { route1 } from './legacy/route1';\n+export const route0 = lazy(() => import('./routes/r0'));","added":42,"removed":17,"artifact":{"id":"art_diff_1","bytes":3303,"mime":"text/x-diff"}}}
{"seq":8,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_update","call_id":"c2","status":"ok"}}
{"seq":9,"generation":1,"turn_id":"t1","step_id":"s2","event":{"type":"tool_done","call_id":"c2","name":"Edit","output":"ok","is_error":false,"duration_ms":38}}
{"seq":10,"generation":1,"turn_id":"t1","step_id":"s3","event":{"type":"assistant_message","text":"Router bumped to 7.2, four call sites updated, tsc is clean."}}
{"seq":11,"generation":1,"turn_id":"t1","event":{"type":"turn_done","turn_id":"t1","model":"claude-sonnet-5-5","text":"","usage":{"prompt_tokens":48211,"completion_tokens":1934,"total_tokens":50145},"context_window":200000,"context_used":41802}}
"#;

/// What a PTY claude tab streams once the daemon tails its JSONL transcript.
const PTY_SCRIPT: &str = r#"
{"seq":1,"generation":0,"turn_id":"p1","event":{"type":"turn_start","turn_id":"p1","user_text":"Why does terraform want to replace the NAT gateway?"}}
{"seq":2,"generation":0,"turn_id":"p1","step_id":"u1","event":{"type":"tool_start","call_id":"toolu_1","name":"Read","arguments":"{\"file_path\":\"C:/work/infra/modules/network/main.tf\"}"}}
{"seq":3,"generation":0,"turn_id":"p1","step_id":"u1","event":{"type":"tool_done","call_id":"toolu_1","name":"Read","output":"212 lines","is_error":false,"duration_ms":2000}}
{"seq":4,"generation":0,"turn_id":"p1","step_id":"u2","event":{"type":"file_diff","call_id":"toolu_2","path":"C:/work/infra/modules/network/main.tf","state":"applied","unified_diff":"@@ -40,3 +40,4 @@\n resource \"aws_nat_gateway\" \"b\" {\n-  subnet_id = var.subnet_b\n+  subnet_id = var.shared_subnet_b\n+  lifecycle { create_before_destroy = true }\n }"}}
{"seq":5,"generation":0,"turn_id":"p1","step_id":"u3","event":{"type":"assistant_message","text":"`subnet_id` moved to the shared VPC, so the gateway is replaced. I added `create_before_destroy` to keep egress up during the swap."}}
{"seq":6,"generation":0,"turn_id":"p1","event":{"type":"turn_done","turn_id":"p1","model":"claude-opus-5-5","text":"","usage":{"prompt_tokens":31877,"completion_tokens":812,"total_tokens":32689}}}
"#;

const ERROR_SCRIPT: &str = r#"
{"seq":1,"generation":1,"turn_id":"t1","event":{"type":"turn_start","turn_id":"t1","user_text":"Find why checkout.spec flakes on CI."}}
{"seq":2,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"tool_start","call_id":"c1","name":"shell","arguments":"{\"command\":\"pnpm playwright test checkout --repeat-each 20\"}"}}
{"seq":3,"generation":1,"turn_id":"t1","step_id":"s1","event":{"type":"tool_done","call_id":"c1","name":"shell","output":"17 passed, 3 failed: timeout waiting for #pay","is_error":true,"duration_ms":91200,"exit_code":1}}
{"seq":4,"generation":1,"turn_id":"t1","event":{"type":"turn_error","turn_id":"t1","code":"context_window","message":"trace output exceeded the context window"}}
"#;
