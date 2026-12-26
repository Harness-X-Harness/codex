use std::sync::Arc;

use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;

use crate::ToolDispatchInvocation;
use crate::ToolDispatchPayload;
use crate::ToolDispatchRequester;
use crate::model::ExecutionStatus;
use crate::model::ExecutionWindow;
use crate::model::RolloutStatus;
use crate::model::TerminalModelObservation;
use crate::model::TerminalObservationSource;
use crate::model::TerminalOperation;
use crate::model::TerminalOperationKind;
use crate::model::TerminalRequest;
use crate::model::TerminalResult;
use crate::model::TerminalSession;
use crate::model::ToolCallKind;
use crate::model::ToolCallSummary;
use crate::payload::PayloadCapture;
use crate::payload::RawPayloadKind;
use crate::payload::RawPayloadRef;
use crate::raw_event::RawTraceEventPayload;
use crate::reducer::test_support::ROOT_THREAD_ID;
use crate::reducer::test_support::append_inference_start;
use crate::reducer::test_support::create_started_writer;
use crate::reducer::test_support::generic_summary;
use crate::reducer::test_support::message;
use crate::reducer::test_support::start_thread;
use crate::reducer::test_support::start_turn;
use crate::reducer::test_support::start_turn_for_thread;
use crate::reducer::test_support::trace_context;
use crate::reducer::test_support::trace_context_for_thread;
use crate::replay_bundle;
use crate::tool_dispatch::ToolDispatchTraceContext;
use crate::writer::TraceWriter;

#[test]
fn exec_tool_reduces_to_terminal_operation_and_session() -> anyhow::Result<()> {
    check_exec_terminal_result("ok\n", /*exit_code*/ 0, Some("ok\n"))
}

#[test]
fn exec_end_retains_exit_code_and_session_when_output_is_omitted() -> anyhow::Result<()> {
    // Numbered lines stay larger than the bundle budget even after compression.
    let output = (0..32_768)
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    check_exec_terminal_result(
        &output, /*exit_code*/ 17, /*expected_stdout*/ None,
    )
}

fn check_exec_terminal_result(
    output: &str,
    exit_code: i32,
    expected_stdout: Option<&str>,
) -> anyhow::Result<()> {
    let (temp, writer) = crate::writer::capture_tests::limited_trace(
        /*body*/ 256 << 10,
        /*bundle*/ 24 << 10,
    )?;
    start_thread(&writer, ROOT_THREAD_ID, "/root")?;
    start_turn(&writer, "turn-1")?;
    append_inference_with_tool_call(&writer)?;

    let invocation_payload = writer.write_json_payload(
        RawPayloadKind::ToolInvocation,
        &json!({
            "tool_name": "exec_command",
            "tool_namespace": null,
            "payload": {
                "type": "function",
                "arguments": "{\"cmd\":\"cargo test\"}"
            }
        }),
    )?;
    let invocation_payload_id = invocation_payload.raw_payload_id.clone();
    let _tool_start = writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::ToolCallStarted {
            tool_call_id: "tool-1".into(),
            model_visible_call_id: Some("call-1".to_string()),
            code_mode_runtime_tool_id: None,
            requester: crate::raw_event::RawToolCallRequester::Model,
            kind: ToolCallKind::ExecCommand,
            summary: generic_summary("exec_command"),
            invocation_payload: Some(invocation_payload),
        },
    )?;

    let runtime_start_payload = writer.write_json_payload(
        RawPayloadKind::ToolRuntimeEvent,
        &json!({
            "call_id": "tool-1",
            "turn_id": "turn-1",
            "command": ["cargo", "test"],
            "cwd": "/repo"
        }),
    )?;
    let runtime_start_payload_id = runtime_start_payload.raw_payload_id.clone();
    let runtime_start = writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::ToolCallRuntimeStarted {
            kind: ToolCallKind::ExecCommand,
            tool_call_id: "tool-1".into(),
            runtime_payload: runtime_start_payload,
        },
    )?;

    let runtime_end_payload = writer.write_json_payload(
        RawPayloadKind::ToolRuntimeEvent,
        &json!({
            "call_id": "tool-1",
            "process_id": "pty-1",
            "turn_id": "turn-1",
            "command": ["cargo", "test"],
            "cwd": "/repo",
            "aggregated_output": output,
            "exit_code": exit_code,
            "status": "completed"
        }),
    )?;
    if expected_stdout.is_none() {
        assert!(runtime_end_payload.capture.is_complete());
        assert!(matches!(runtime_end_payload.parts.as_slice(), [child]
            if matches!(child.capture, PayloadCapture::Omitted { .. })));
    }
    let runtime_end_payload_id = runtime_end_payload.raw_payload_id.clone();
    let runtime_end = writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::ToolCallRuntimeEnded {
            tool_call_id: "tool-1".into(),
            status: ExecutionStatus::Completed,
            runtime_payload: runtime_end_payload,
        },
    )?;

    let result_payload = writer.write_json_payload(
        RawPayloadKind::ToolResult,
        &json!({
            "type": "direct_response",
            "response_item": {
                "type": "function_call_output",
                "call_id": "call-1",
                "output": "ok\n"
            }
        }),
    )?;
    let result_payload_id = result_payload.raw_payload_id.clone();
    writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::ToolCallEnded {
            tool_call_id: "tool-1".into(),
            status: ExecutionStatus::Completed,
            result_payload: Some(result_payload),
        },
    )?;

    start_turn(&writer, "turn-2")?;
    append_followup_with_tool_output(&writer)?;

    let rollout = replay_bundle(temp.path())?;
    let operation_id = "terminal_operation:1".to_string();
    let output_item_id = rollout.inference_calls["inference-2"]
        .request_item_ids
        .last()
        .expect("tool output item")
        .clone();

    assert_eq!(
        rollout.tool_calls["tool-1"].terminal_operation_id,
        Some(operation_id.clone()),
    );
    assert_eq!(
        rollout.tool_calls["tool-1"].raw_invocation_payload_id,
        Some(invocation_payload_id),
    );
    assert_eq!(
        rollout.tool_calls["tool-1"].raw_result_payload_id,
        Some(result_payload_id),
    );
    assert_eq!(
        rollout.tool_calls["tool-1"].raw_runtime_payload_ids,
        vec![
            runtime_start_payload_id.clone(),
            runtime_end_payload_id.clone()
        ],
    );
    assert_eq!(
        rollout.tool_calls["tool-1"].summary,
        ToolCallSummary::Terminal {
            operation_id: operation_id.clone(),
        },
    );
    assert_eq!(
        rollout.terminal_operations[&operation_id],
        TerminalOperation {
            operation_id: operation_id.clone(),
            terminal_id: Some("terminal_session:terminal_operation:1".to_string()),
            tool_call_id: "tool-1".into(),
            kind: TerminalOperationKind::ExecCommand,
            execution: ExecutionWindow {
                started_at_unix_ms: runtime_start.wall_time_unix_ms,
                started_seq: runtime_start.seq,
                ended_at_unix_ms: Some(runtime_end.wall_time_unix_ms),
                ended_seq: Some(runtime_end.seq),
                status: ExecutionStatus::Completed,
            },
            request: TerminalRequest::ExecCommand {
                command: vec!["cargo".to_string(), "test".to_string()],
                display_command: "cargo test".to_string(),
                cwd: "/repo".to_string(),
                yield_time_ms: None,
                max_output_tokens: None,
            },
            result: Some(TerminalResult {
                exit_code: Some(exit_code),
                stdout: expected_stdout.unwrap_or_default().to_string(),
                stderr: String::new(),
                formatted_output: None,
                original_token_count: None,
                chunk_id: None,
            }),
            model_observations: vec![TerminalModelObservation {
                call_item_ids: rollout.inference_calls["inference-1"]
                    .response_item_ids
                    .clone(),
                output_item_ids: vec![output_item_id],
                source: TerminalObservationSource::DirectToolCall,
            }],
            raw_payload_ids: vec![runtime_start_payload_id, runtime_end_payload_id],
        },
    );
    assert_eq!(
        rollout.terminal_sessions["terminal_session:terminal_operation:1"],
        TerminalSession {
            terminal_id: "terminal_session:terminal_operation:1".to_string(),
            thread_id: "thread-root".to_string(),
            created_by_operation_id: operation_id.clone(),
            operation_ids: vec![operation_id],
            execution: ExecutionWindow {
                started_at_unix_ms: runtime_start.wall_time_unix_ms,
                started_seq: runtime_start.seq,
                ended_at_unix_ms: None,
                ended_seq: None,
                status: ExecutionStatus::Running,
            },
        },
    );

    Ok(())
}

#[test]
fn reused_process_ids_keep_sessions_and_stdin_joins_distinct() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;
    start_thread(&writer, "child", "/root/child")?;
    start_turn_for_thread(&writer, "child", "child-turn")?;
    let mut reused_stdin = None;

    // Real rollouts reuse process IDs both across threads and after an exec
    // finishes. Polls must stay with the corresponding exec, not the last
    // occurrence of the process number anywhere in the rollout.
    for (index, (thread, turn, kind)) in [
        ("thread-root", "turn-1", ToolCallKind::ExecCommand),
        ("child", "child-turn", ToolCallKind::ExecCommand),
        ("thread-root", "turn-1", ToolCallKind::WriteStdin),
        ("child", "child-turn", ToolCallKind::WriteStdin),
        ("thread-root", "turn-1", ToolCallKind::ExecCommand),
        ("thread-root", "turn-1", ToolCallKind::WriteStdin),
        ("child", "resumed-turn", ToolCallKind::WriteStdin),
    ]
    .into_iter()
    .enumerate()
    {
        if turn == "resumed-turn" {
            writer.append(RawTraceEventPayload::ThreadEnded {
                thread_id: thread.to_string(),
                status: RolloutStatus::Completed,
            })?;
            writer.append(RawTraceEventPayload::ThreadResumed {
                thread_id: thread.to_string(),
            })?;
            start_turn_for_thread(&writer, thread, turn)?;
        }
        if index == 4 {
            let response = writer.write_json_payload(
                RawPayloadKind::ToolRuntimeEvent,
                &json!({"process_id": "123", "exit_code": 0}),
            )?;
            writer.append_with_context(
                trace_context("turn-1"),
                RawTraceEventPayload::ToolCallRuntimeEnded {
                    tool_call_id: "tool-0".into(),
                    status: ExecutionStatus::Completed,
                    runtime_payload: response,
                },
            )?;
        }
        let tool_call_id = crate::ToolCallId::from(format!("tool-{index}"));
        writer.append_with_context(
            trace_context_for_thread(thread, turn),
            RawTraceEventPayload::ToolCallStarted {
                tool_call_id: tool_call_id.clone(),
                model_visible_call_id: None,
                code_mode_runtime_tool_id: None,
                requester: crate::raw_event::RawToolCallRequester::Model,
                kind: kind.clone(),
                summary: generic_summary("terminal"),
                invocation_payload: None,
            },
        )?;
        let request = writer.write_json_payload(
            RawPayloadKind::ToolRuntimeEvent,
            &json!({
                "process_id": "123",
                "command": ["bash"],
                "cwd": "/repo",
                "interaction_input": (index == 5).then_some("echo hi\n"),
            }),
        )?;
        let request_id = request.raw_payload_id.clone();
        let runtime_start = writer.append_with_context(
            trace_context_for_thread(thread, turn),
            RawTraceEventPayload::ToolCallRuntimeStarted {
                kind,
                tool_call_id,
                runtime_payload: request,
            },
        )?;
        if index == 5 {
            reused_stdin = Some((runtime_start, request_id));
        }
    }

    let rollout = replay_bundle(temp.path())?;
    let groups = rollout
        .terminal_sessions
        .values()
        .map(|session| {
            let calls = session
                .operation_ids
                .iter()
                .map(|id| {
                    let operation = &rollout.terminal_operations[id];
                    assert_eq!(operation.terminal_id.as_ref(), Some(&session.terminal_id));
                    operation.tool_call_id.as_str()
                })
                .collect::<Vec<_>>();
            (session.thread_id.as_str(), calls)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        groups,
        vec![
            ("thread-root", vec!["tool-0", "tool-2"]),
            ("child", vec!["tool-1", "tool-3"]),
            ("thread-root", vec!["tool-4", "tool-5"]),
            ("child", vec!["tool-6"]),
        ],
    );
    let (runtime_start, request_id) = reused_stdin.unwrap();
    assert_eq!(
        rollout.terminal_operations["terminal_operation:6"],
        TerminalOperation {
            operation_id: "terminal_operation:6".to_string(),
            terminal_id: Some("terminal_session:terminal_operation:5".to_string()),
            tool_call_id: "tool-5".into(),
            kind: TerminalOperationKind::WriteStdin,
            execution: ExecutionWindow {
                started_at_unix_ms: runtime_start.wall_time_unix_ms,
                started_seq: runtime_start.seq,
                ended_at_unix_ms: None,
                ended_seq: None,
                status: ExecutionStatus::Running,
            },
            request: TerminalRequest::WriteStdin {
                stdin: "echo hi\n".to_string(),
                yield_time_ms: None,
                max_output_tokens: None,
            },
            result: None,
            model_observations: Vec::new(),
            raw_payload_ids: vec![request_id],
        },
    );

    // Stdin started while tool-0 owned the handle, but dispatch was delayed
    // until tool-4 replaced it. Only its session membership should change.
    writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::StdinTargetResolved {
            tool_call_id: "tool-2".into(),
            exec_tool_call_id: "tool-4".into(),
        },
    )?;
    let mut expected = rollout;
    let previous = "terminal_session:terminal_operation:1";
    let resolved = "terminal_session:terminal_operation:5";
    expected
        .terminal_sessions
        .get_mut(previous)
        .unwrap()
        .operation_ids = vec!["terminal_operation:1".to_string()];
    expected
        .terminal_sessions
        .get_mut(resolved)
        .unwrap()
        .operation_ids
        .push("terminal_operation:3".to_string());
    expected
        .terminal_operations
        .get_mut("terminal_operation:3")
        .unwrap()
        .terminal_id = Some(resolved.to_string());
    assert_eq!(replay_bundle(temp.path())?, expected);
    Ok(())
}

#[test]
fn dispatch_write_stdin_payload_reduces_to_terminal_operation() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;

    let request_payload = writer.write_json_payload(
        RawPayloadKind::ToolInvocation,
        &json!({
            "tool_name": "write_stdin",
            "tool_namespace": null,
            "payload": {
                "type": "function",
                "arguments": json!({
                    "session_id": 123,
                    "chars": "echo hi\n",
                    "yield_time_ms": 250,
                    "max_output_tokens": 2000
                }).to_string()
            }
        }),
    )?;
    let request_payload_id = request_payload.raw_payload_id.clone();
    let tool_start = writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::ToolCallStarted {
            tool_call_id: "tool-stdin".into(),
            model_visible_call_id: Some("call-stdin".to_string()),
            code_mode_runtime_tool_id: None,
            requester: crate::raw_event::RawToolCallRequester::Model,
            kind: ToolCallKind::WriteStdin,
            summary: generic_summary("write_stdin"),
            invocation_payload: Some(request_payload),
        },
    )?;

    let response_payload = writer.write_json_payload(
        RawPayloadKind::ToolResult,
        &json!({
            "type": "direct_response",
            "response_item": {
                "type": "function_call_output",
                "call_id": "call-stdin",
                "output": "hi\n"
            }
        }),
    )?;
    let response_payload_id = response_payload.raw_payload_id.clone();
    let tool_end = writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::ToolCallEnded {
            tool_call_id: "tool-stdin".into(),
            status: ExecutionStatus::Completed,
            result_payload: Some(response_payload),
        },
    )?;

    let rollout = replay_bundle(temp.path())?;
    let operation_id = "terminal_operation:1".to_string();

    assert_eq!(
        rollout.tool_calls["tool-stdin"].terminal_operation_id,
        Some(operation_id.clone()),
    );
    assert_eq!(
        rollout.tool_calls["tool-stdin"].summary,
        ToolCallSummary::Terminal {
            operation_id: operation_id.clone(),
        },
    );
    assert_eq!(
        rollout.terminal_operations[&operation_id],
        TerminalOperation {
            operation_id: operation_id.clone(),
            terminal_id: Some("terminal_session:terminal_operation:1".to_string()),
            tool_call_id: "tool-stdin".into(),
            kind: TerminalOperationKind::WriteStdin,
            execution: ExecutionWindow {
                started_at_unix_ms: tool_start.wall_time_unix_ms,
                started_seq: tool_start.seq,
                ended_at_unix_ms: Some(tool_end.wall_time_unix_ms),
                ended_seq: Some(tool_end.seq),
                status: ExecutionStatus::Completed,
            },
            request: TerminalRequest::WriteStdin {
                stdin: "echo hi\n".to_string(),
                yield_time_ms: Some(250),
                max_output_tokens: Some(2000),
            },
            result: Some(TerminalResult {
                exit_code: None,
                stdout: "hi\n".to_string(),
                stderr: String::new(),
                formatted_output: Some("hi\n".to_string()),
                original_token_count: None,
                chunk_id: None,
            }),
            model_observations: Vec::new(),
            raw_payload_ids: vec![request_payload_id, response_payload_id],
        },
    );
    assert_eq!(
        rollout.terminal_sessions["terminal_session:terminal_operation:1"],
        TerminalSession {
            terminal_id: "terminal_session:terminal_operation:1".to_string(),
            thread_id: "thread-root".to_string(),
            created_by_operation_id: operation_id.clone(),
            operation_ids: vec![operation_id],
            execution: ExecutionWindow {
                started_at_unix_ms: tool_start.wall_time_unix_ms,
                started_seq: tool_start.seq,
                ended_at_unix_ms: None,
                ended_seq: None,
                status: ExecutionStatus::Running,
            },
        },
    );

    Ok(())
}

#[test]
fn invalid_write_stdin_arguments_remain_failed_tool_calls() -> anyhow::Result<()> {
    for arguments in [r#"{"session_id": "#, "{}", r#"{"session_id": null}"#] {
        let temp = TempDir::new()?;
        let writer = Arc::new(create_started_writer(&temp)?);
        start_turn(&writer, "turn-1")?;
        let dispatch = ToolDispatchTraceContext::start(
            Arc::clone(&writer),
            ToolDispatchInvocation {
                thread_id: ROOT_THREAD_ID.to_string(),
                codex_turn_id: "turn-1".to_string(),
                tool_call_id: "call-stdin".into(),
                tool_name: "write_stdin".to_string(),
                tool_namespace: None,
                requester: ToolDispatchRequester::Model {
                    model_visible_call_id: "call-stdin".to_string(),
                },
                payload: ToolDispatchPayload::Function {
                    arguments: arguments.to_string(),
                },
            },
        );
        dispatch.record_failed("invalid arguments");

        writer.flush()?;
        let rollout = replay_bundle(temp.path())?;
        let call = &rollout.tool_calls["call-stdin"];
        assert_eq!(call.execution.status, ExecutionStatus::Failed);
        assert_eq!(call.terminal_operation_id, None);
        assert!(rollout.terminal_operations.is_empty());
        assert!(rollout.terminal_sessions.is_empty());
        // The failed call still retains its original arguments and error.
        for (id, expected) in [
            (
                call.raw_invocation_payload_id.as_ref().unwrap(),
                json!({"tool_name": "write_stdin", "tool_namespace": null,
                    "payload": {"type": "function", "arguments": arguments}}),
            ),
            (
                call.raw_result_payload_id.as_ref().unwrap(),
                json!({"type": "error", "error": "invalid arguments"}),
            ),
        ] {
            let mut reader = crate::PayloadReader::new(temp.path());
            let payload = reader.read(&rollout.raw_payloads[id])?;
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(payload)?,
                expected
            );
        }
    }
    Ok(())
}

#[test]
fn code_mode_write_stdin_result_projects_structured_exec_fields() -> anyhow::Result<()> {
    check_code_mode_write_stdin_result(/*body_limit*/ 128 << 10)
}

#[test]
fn capped_code_mode_write_stdin_retains_structured_exec_fields() -> anyhow::Result<()> {
    check_code_mode_write_stdin_result(/*body_limit*/ 4096)
}

fn check_code_mode_write_stdin_result(body_limit: usize) -> anyhow::Result<()> {
    let output = "x".repeat(80 << 10);
    let response = json!({
        "type": "code_mode_response",
        "value": {
            "chunk_id": "abc123",
            "wall_time_seconds": 1.25,
            "exit_code": 0,
            "original_token_count": 3,
            "output": output
        }
    });
    let retained_output = (body_limit > output.len()).then_some(output);
    assert_eq!(
        replay_write_stdin_result(body_limit, response, ExecutionStatus::Completed)?,
        Some(TerminalResult {
            exit_code: Some(0),
            stdout: retained_output.clone().unwrap_or_default(),
            stderr: String::new(),
            formatted_output: retained_output,
            original_token_count: Some(3),
            chunk_id: Some("abc123".to_string()),
        }),
    );
    Ok(())
}

#[test]
fn capped_write_stdin_only_recovers_structured_output() -> anyhow::Result<()> {
    let body_limit = 4 << 10;
    let text = "x".repeat(80 << 10);
    for (response, status) in [
        (
            json!({"type": "direct_response", "response_item": {"type": "function_call_output", "output": text}}),
            ExecutionStatus::Completed,
        ),
        (
            json!({"type": "error", "error": text}),
            ExecutionStatus::Failed,
        ),
        // A literal null and a gap elsewhere do not identify a missing terminal output.
        (
            json!({"type": "code_mode_response", "value": {"output": null, "text": text}}),
            ExecutionStatus::Completed,
        ),
    ] {
        assert_eq!(
            replay_write_stdin_result(body_limit, response, status)?,
            None
        );
    }
    let response = json!({
        "type": "code_mode_response",
        "value": {"output": "done", "exit_code": 17, "text": text},
    });
    assert_eq!(
        replay_write_stdin_result(body_limit, response, ExecutionStatus::Completed)?,
        Some(TerminalResult {
            exit_code: Some(17),
            stdout: "done".into(),
            formatted_output: Some("done".into()),
            stderr: String::new(),
            original_token_count: None,
            chunk_id: None,
        })
    );
    Ok(())
}

fn replay_write_stdin_result(
    body_limit: usize,
    response: serde_json::Value,
    status: ExecutionStatus,
) -> anyhow::Result<Option<TerminalResult>> {
    let (temp, writer) =
        crate::writer::capture_tests::limited_trace(body_limit, /*bundle*/ 1 << 20)?;
    start_thread(&writer, ROOT_THREAD_ID, "/root")?;
    start_turn(&writer, "turn-1")?;

    let request_payload = writer.write_json_payload(
        RawPayloadKind::ToolInvocation,
        &json!({
            "tool_name": "write_stdin",
            "tool_namespace": null,
            "payload": {
                "type": "function",
                "arguments": json!({
                    "session_id": 456,
                    "chars": "",
                    "yield_time_ms": 1000,
                    "max_output_tokens": 4000
                }).to_string()
            }
        }),
    )?;
    writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::CodeCellStarted {
            runtime_cell_id: "cell-1".to_string(),
            model_visible_call_id: "call-code".to_string(),
            source_js: "await tools.write_stdin({ chars: '' })".to_string(),
        },
    )?;
    writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::ToolCallStarted {
            tool_call_id: "tool-stdin".into(),
            model_visible_call_id: None,
            code_mode_runtime_tool_id: Some("runtime-tool-1".to_string()),
            requester: crate::raw_event::RawToolCallRequester::CodeCell {
                runtime_cell_id: "cell-1".to_string(),
            },
            kind: ToolCallKind::WriteStdin,
            summary: generic_summary("write_stdin"),
            invocation_payload: Some(request_payload),
        },
    )?;
    writer.event_with_payload(
        trace_context("turn-1"),
        RawPayloadKind::ToolResult,
        &response,
        move |response_payload| RawTraceEventPayload::ToolCallEnded {
            tool_call_id: "tool-stdin".into(),
            status,
            result_payload: Some(response_payload),
        },
    )?;
    writer.flush()?;

    let rollout = replay_bundle(temp.path())?;
    Ok(rollout.terminal_operations["terminal_operation:1"]
        .result
        .clone())
}

#[test]
fn whole_number_stdin_replay_joins_runtime_sessions_and_preserves_limits() -> anyhow::Result<()> {
    for (runtime_id, aliases) in [
        ("123", ["123", "123.0", "1.23e2", "12300e-2"]),
        ("0", ["0", "-0.0", "0e999", "-0e-999"]),
        (
            "2147483647",
            [
                "2147483647",
                "2147483647.0",
                "2.147483647e9",
                "21474836470e-1",
            ],
        ),
        (
            "-2147483648",
            [
                "-2147483648",
                "-2147483648.0",
                "-2.147483648e9",
                "-21474836480e-1",
            ],
        ),
    ] {
        let temp = TempDir::new()?;
        let writer = create_started_writer(&temp)?;
        start_turn(&writer, "turn-1")?;
        writer.append_with_context(
            trace_context("turn-1"),
            RawTraceEventPayload::ToolCallStarted {
                tool_call_id: "tool-exec".into(),
                model_visible_call_id: None,
                code_mode_runtime_tool_id: None,
                requester: crate::raw_event::RawToolCallRequester::Model,
                kind: ToolCallKind::ExecCommand,
                summary: generic_summary("exec_command"),
                invocation_payload: None,
            },
        )?;
        let runtime_payload = writer.write_json_payload(
            RawPayloadKind::ToolRuntimeEvent,
            &json!({"process_id": runtime_id, "command": ["bash"], "cwd": "/repo"}),
        )?;
        writer.append_with_context(
            trace_context("turn-1"),
            RawTraceEventPayload::ToolCallRuntimeStarted {
                kind: ToolCallKind::ExecCommand,
                tool_call_id: "tool-exec".into(),
                runtime_payload,
            },
        )?;

        let mut recorded = Vec::new();
        for (index, session_id) in aliases.into_iter().enumerate() {
            let (limits, yield_time_ms, max_output_tokens) = match index {
                0 => (
                    r#", "yield_time_ms": 2.5e2, "max_output_tokens": 2e3"#.to_string(),
                    Some(250),
                    Some(2000),
                ),
                1 => (
                    format!(
                        r#", "yield_time_ms": {}.0, "max_output_tokens": {}.0"#,
                        u64::MAX,
                        usize::MAX,
                    ),
                    Some(u64::MAX),
                    Some(usize::MAX),
                ),
                2 => (String::new(), None, None),
                _ => (
                    r#", "yield_time_ms": null, "max_output_tokens": null"#.to_string(),
                    None,
                    None,
                ),
            };
            let tool_call_id = format!("stdin-{index}");
            let arguments =
                format!(r#"{{ "session_id": {session_id}, "chars": "echo hi\n"{limits} }}"#);
            let payloads = append_dispatch_stdin(
                &writer,
                &tool_call_id,
                &arguments,
                ExecutionStatus::Completed,
                json!({
                    "type": "direct_response",
                    "response_item": {
                        "type": "function_call_output",
                        "call_id": tool_call_id,
                        "output": "hi\n",
                    },
                }),
            )?;
            recorded.push((tool_call_id, yield_time_ms, max_output_tokens, payloads));
        }

        let rollout = replay_bundle(temp.path())?;
        assert_eq!(rollout.terminal_sessions.len(), 1);
        assert_eq!(rollout.terminal_operations.len(), 5);
        let mut operation_ids = vec!["terminal_operation:1".to_string()];
        for (tool_call_id, yield_time_ms, max_output_tokens, payloads) in recorded {
            let tool = &rollout.tool_calls[tool_call_id.as_str()];
            let operation_id = tool
                .terminal_operation_id
                .as_ref()
                .expect("stdin operation");
            let operation = &rollout.terminal_operations[operation_id];
            operation_ids.push(operation_id.clone());
            assert_eq!(
                (
                    &operation.terminal_id,
                    &operation.request,
                    &operation.raw_payload_ids,
                ),
                (
                    &Some("terminal_session:terminal_operation:1".to_string()),
                    &TerminalRequest::WriteStdin {
                        stdin: "echo hi\n".to_string(),
                        yield_time_ms,
                        max_output_tokens,
                    },
                    &payloads
                        .iter()
                        .map(|(reference, _)| reference.raw_payload_id.clone())
                        .collect::<Vec<_>>(),
                ),
            );
            assert_eq!(
                (&tool.raw_invocation_payload_id, &tool.raw_result_payload_id),
                (
                    &Some(payloads[0].0.raw_payload_id.clone()),
                    &Some(payloads[1].0.raw_payload_id.clone()),
                ),
            );
            let mut reader = crate::PayloadReader::new(temp.path());
            for (reference, original) in payloads {
                assert_eq!(rollout.raw_payloads[&reference.raw_payload_id], reference);
                assert_eq!(reader.read(&reference)?, serde_json::to_vec(&original)?);
            }
        }
        assert_eq!(
            rollout.terminal_sessions["terminal_session:terminal_operation:1"].operation_ids,
            operation_ids,
        );
    }
    Ok(())
}

#[test]
fn whole_number_stdin_replay_preserves_historical_keys_and_raw_evidence() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let writer = create_started_writer(&temp)?;
    start_turn(&writer, "turn-1")?;
    let mut recorded = Vec::new();
    for (session_id, expected_key) in [
        ("123.0", "123"),
        (r#""123.0""#, "123.0"),
        (r#""1.23e2""#, "1.23e2"),
        (r#""pty-1""#, "pty-1"),
        (r#"" 123 ""#, " 123 "),
        (r#"{"$serde_json::private::Number":"456.0"}"#, "456.0"),
        ("123.5", "123.5"),
        ("123.50", "123.50"),
        ("123.00000000000000000001", "123.00000000000000000001"),
        ("2147483648", "2147483648"),
        ("2147483648.0", "2147483648.0"),
        ("-2147483649", "-2147483649"),
        ("9007199254740993", "9007199254740993"),
        ("9007199254740993.0", "9007199254740993.0"),
        ("1E100", "1e+100"),
    ] {
        let tool_call_id = format!("stdin-{}", recorded.len());
        let raw_session_id = serde_json::value::RawValue::from_string(session_id.to_string())?;
        assert_eq!(
            super::process_id_from_json(&raw_session_id).as_deref(),
            Some(expected_key),
        );
        let arguments = format!(r#"{{"session_id":{session_id}}}"#);
        let payloads = append_dispatch_stdin(
            &writer,
            &tool_call_id,
            &arguments,
            ExecutionStatus::Failed,
            json!({"type": "error", "error": "historical stdin failure"}),
        )?;
        recorded.push((tool_call_id, payloads));
    }

    let rollout = replay_bundle(temp.path())?;
    assert_eq!(rollout.terminal_sessions.len(), recorded.len());
    assert_eq!(rollout.terminal_operations.len(), recorded.len());
    for (tool_call_id, payloads) in recorded {
        let tool = &rollout.tool_calls[tool_call_id.as_str()];
        let operation_id = tool
            .terminal_operation_id
            .as_ref()
            .expect("historical stdin operation");
        let operation = &rollout.terminal_operations[operation_id];
        let terminal_id = format!("terminal_session:{operation_id}");
        assert_eq!(operation.terminal_id.as_ref(), Some(&terminal_id));
        assert_eq!(
            rollout.terminal_sessions[&terminal_id].operation_ids,
            vec![operation_id.clone()],
        );
        assert_eq!(operation.execution.status, ExecutionStatus::Failed);
        assert_eq!(
            operation.result,
            Some(TerminalResult {
                exit_code: None,
                stdout: String::new(),
                stderr: "historical stdin failure".to_string(),
                formatted_output: Some("historical stdin failure".to_string()),
                original_token_count: None,
                chunk_id: None,
            }),
        );
        assert_eq!(
            operation.raw_payload_ids,
            payloads
                .iter()
                .map(|(reference, _)| reference.raw_payload_id.clone())
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            (&tool.raw_invocation_payload_id, &tool.raw_result_payload_id),
            (
                &Some(payloads[0].0.raw_payload_id.clone()),
                &Some(payloads[1].0.raw_payload_id.clone()),
            ),
        );
        let mut reader = crate::PayloadReader::new(temp.path());
        for (reference, original) in payloads {
            assert_eq!(rollout.raw_payloads[&reference.raw_payload_id], reference);
            assert_eq!(reader.read(&reference)?, serde_json::to_vec(&original)?);
        }
    }
    Ok(())
}

#[test]
fn whole_number_stdin_replay_rejects_invalid_limits_and_missing_session_keys() -> anyhow::Result<()>
{
    let mut arguments = Vec::new();
    for field in ["yield_time_ms", "max_output_tokens"] {
        for value in [
            "-1",
            "0.5",
            "1e-1",
            "1.00000000000000000001",
            "18446744073709551616",
            r#""250""#,
            "true",
            "[]",
            "{}",
        ] {
            arguments.push(format!(r#"{{"session_id":123,"{field}":{value}}}"#));
        }
    }
    arguments.extend(
        [
            "{}",
            r#"{"session_id":null}"#,
            r#"{"session_id":""}"#,
            r#"{"session_id":true}"#,
            r#"{"session_id":[]}"#,
            r#"{"session_id":{}}"#,
            // Current serde_json rejects nested RawValue sentinels. Retain the
            // failed call and exact bytes, without fabricating a terminal key.
            r#"{"session_id":{"$serde_json::private::RawValue":"789.0"}}"#,
        ]
        .map(str::to_string),
    );
    for arguments in arguments {
        let temp = TempDir::new()?;
        let writer = create_started_writer(&temp)?;
        start_turn(&writer, "turn-1")?;
        let payloads = append_dispatch_stdin(
            &writer,
            "stdin-invalid",
            &arguments,
            ExecutionStatus::Failed,
            json!({"type": "error", "error": "invalid stdin arguments"}),
        )?;
        // Invalid model arguments are failed calls, not corrupt traces. They
        // must not fabricate a terminal operation or discard the raw evidence.
        let rollout = replay_bundle(temp.path())?;
        assert_eq!(rollout.tool_calls.len(), 1, "{arguments}");
        let call = &rollout.tool_calls["stdin-invalid"];
        assert_eq!(call.kind, ToolCallKind::WriteStdin, "{arguments}");
        assert_eq!(
            call.execution.status,
            ExecutionStatus::Failed,
            "{arguments}"
        );
        assert_eq!(call.summary, generic_summary("write_stdin"), "{arguments}");
        assert_eq!(call.terminal_operation_id, None, "{arguments}");
        assert!(rollout.terminal_operations.is_empty(), "{arguments}");
        assert!(rollout.terminal_sessions.is_empty(), "{arguments}");
        assert_eq!(
            (&call.raw_invocation_payload_id, &call.raw_result_payload_id),
            (
                &Some(payloads[0].0.raw_payload_id.clone()),
                &Some(payloads[1].0.raw_payload_id.clone()),
            ),
            "{arguments}",
        );
        let mut reader = crate::PayloadReader::new(temp.path());
        for (reference, original) in payloads {
            assert_eq!(rollout.raw_payloads[&reference.raw_payload_id], reference);
            assert_eq!(
                reader.read(&reference)?,
                serde_json::to_vec(&original)?,
                "{arguments}"
            );
        }
    }
    Ok(())
}

fn append_dispatch_stdin(
    writer: &TraceWriter,
    tool_call_id: &str,
    arguments: &str,
    status: ExecutionStatus,
    response: serde_json::Value,
) -> anyhow::Result<[(RawPayloadRef, serde_json::Value); 2]> {
    let invocation = json!({
        "tool_name": "write_stdin",
        "tool_namespace": null,
        "payload": {"type": "function", "arguments": arguments}
    });
    let invocation_payload =
        writer.write_json_payload(RawPayloadKind::ToolInvocation, &invocation)?;
    writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::ToolCallStarted {
            tool_call_id: tool_call_id.into(),
            model_visible_call_id: None,
            code_mode_runtime_tool_id: None,
            requester: crate::raw_event::RawToolCallRequester::Model,
            kind: ToolCallKind::WriteStdin,
            summary: generic_summary("write_stdin"),
            invocation_payload: Some(invocation_payload.clone()),
        },
    )?;
    let response_payload = writer.write_json_payload(RawPayloadKind::ToolResult, &response)?;
    writer.append_with_context(
        trace_context("turn-1"),
        RawTraceEventPayload::ToolCallEnded {
            tool_call_id: tool_call_id.into(),
            status,
            result_payload: Some(response_payload.clone()),
        },
    )?;
    Ok([
        (invocation_payload, invocation),
        (response_payload, response),
    ])
}

fn append_inference_with_tool_call(writer: &TraceWriter) -> anyhow::Result<()> {
    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "input": [message("user", "run tests")]
        }),
    )?;
    append_inference_start(writer, "inference-1", "turn-1", request)?;

    let response = writer.write_json_payload(
        RawPayloadKind::InferenceResponse,
        &json!({
            "response_id": "resp-1",
            "output_items": [{
                "type": "function_call",
                "name": "exec_command",
                "arguments": "{\"cmd\":\"cargo test\"}",
                "call_id": "call-1"
            }]
        }),
    )?;
    writer.append(RawTraceEventPayload::InferenceCompleted {
        inference_call_id: "inference-1".to_string(),
        response_id: Some("resp-1".to_string()),
        upstream_request_id: None,
        response_payload: response,
    })?;
    Ok(())
}

fn append_followup_with_tool_output(writer: &TraceWriter) -> anyhow::Result<()> {
    let request = writer.write_json_payload(
        RawPayloadKind::InferenceRequest,
        &json!({
            "previous_response_id": "resp-1",
            "input": [{
                "type": "function_call_output",
                "call_id": "call-1",
                "output": "ok\n"
            }]
        }),
    )?;
    append_inference_start(writer, "inference-2", "turn-2", request)?;
    Ok(())
}
