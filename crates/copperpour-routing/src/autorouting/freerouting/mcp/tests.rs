use super::*;
use copperpour_ipc::{IpcEffectiveRoutingRules, IpcRoutingRules};

#[cfg(windows)]
fn process_is_running(pid: u32) -> bool {
    let output = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output()
        .expect("run tasklist");
    String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
}

#[cfg(not(windows))]
fn process_is_running(pid: u32) -> bool {
    std::process::Command::new("sh")
        .args(["-c", &format!("kill -0 {pid} 2>/dev/null")])
        .status()
        .expect("probe process")
        .success()
}

async fn wait_for_process_exit(pid: u32) -> bool {
    for _ in 0..50 {
        if !process_is_running(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

fn routing_rules() -> IpcEffectiveRoutingRules {
    ["GND", "VCC"]
        .into_iter()
        .map(|net| {
            (
                net.to_string(),
                IpcRoutingRules {
                    class_name: "Default".to_string(),
                    constituents: vec!["Default".to_string()],
                    track_width_mm: Some(0.25),
                    clearance_mm: Some(0.2),
                    via_diameter_mm: Some(0.6),
                    via_drill_mm: Some(0.3),
                },
            )
        })
        .collect()
}

#[test]
fn progress_output_on_stdout_is_not_a_message() {
    for line in [
        "#",
        "####",
        "",
        "   ",
        "Routing pass 3...",
        "{not json",
        "[1,2]",
    ] {
        assert!(json_rpc_message(line).is_none(), "{line:?}");
    }
    let message = json_rpc_message(r#" {"jsonrpc":"2.0","id":7,"result":{}} "#).unwrap();
    assert_eq!(message["id"], 7);
}

/// A client whose "server" is `sh -c script`: it reads the request line,
/// then prints whatever the script prints.
#[cfg(unix)]
fn scripted_client(script: &str) -> LocalMcpClient {
    let mut command = Command::new("sh");
    command
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    LocalMcpClient::spawn_command(command).expect("spawn scripted MCP server")
}

#[cfg(unix)]
#[tokio::test]
async fn request_skips_progress_lines_before_the_response() {
    let mut client = scripted_client(
        r#"read line; echo '#'; echo '####'; echo; echo '{"jsonrpc":"2.0","id":1,"result":{"ok":true}}'"#,
    );
    let result = client
        .request("tools/list", json!({}), Duration::from_secs(10))
        .await
        .expect("the response after the progress lines is returned");
    assert_eq!(result, json!({ "ok": true }));
    client.close().await;
}

#[test]
fn freerouting_mcp_timeout_budgets_match_documented_limits() {
    // Documented production budgets for local Freerouting MCP startup,
    // per-request RPCs, and graceful shutdown before kill.
    assert_eq!(STARTUP_TIMEOUT, Duration::from_secs(30));
    assert_eq!(REQUEST_TIMEOUT, Duration::from_secs(30));
    assert_eq!(SHUTDOWN_TIMEOUT, Duration::from_secs(3));
}

#[cfg(unix)]
#[tokio::test]
async fn request_with_only_progress_lines_times_out() {
    with_test_timings(
        TestTimings {
            shutdown_timeout: Some(Duration::from_millis(200)),
            ..Default::default()
        },
        async {
            let mut client =
                scripted_client("read line; while true; do echo '#'; sleep 0.02; done");
            let error = client
                .request("tools/list", json!({}), Duration::from_millis(250))
                .await
                .expect_err("progress lines alone are not a response");
            assert!(
                error.to_string().contains("timed out"),
                "unexpected error: {error:#}"
            );
            client.close().await;
        },
    )
    .await;
}

/// The tool schemas `validate_tool_contracts` accepts, as `tools/list`
/// returns them. Only the unix tests use it.
#[cfg(unix)]
fn conforming_tools_list() -> Value {
    let object = |properties: Value, required: Value| json!({ "type": "object", "properties": properties, "required": required });
    let file = object(
        json!({ "jobId": { "type": "string" }, "filePath": { "type": "string" } }),
        json!(["jobId", "filePath"]),
    );
    let by_path = object(
        json!({ "path": object(json!({ "jobId": { "type": "string" } }), json!(["jobId"])) }),
        json!(["path"]),
    );
    let tool = |name: &str, schema: &Value| json!({ "name": name, "inputSchema": schema });
    json!({ "tools": [
        tool("create_session", &object(json!({}), json!([]))),
        tool(
            "enqueue_job",
            &object(
                json!({ "body": object(json!({ "session_id": { "type": "string" } }), json!(["session_id"])) }),
                json!(["body"]),
            ),
        ),
        tool("upload_job_input_from_local_file", &file),
        tool("start_job", &by_path),
        tool("get_job_details", &by_path),
        tool("cancel_job", &by_path),
        tool("download_job_output_to_local_file", &file),
    ] })
}

/// The line that starts the optimizer in the log of the scripted job, whose
/// id is `job123`.
#[cfg(unix)]
const OPTIMIZER_STARTED: &str = "INFO   [JOB123] Optimization stage started on board 'a'. Baseline router score: 980.71, optimizer score: 71.70, incomplete connections: 0, clearance violations: 0.\n";

#[cfg(unix)]
#[tokio::test]
async fn an_empty_download_during_optimization_is_retried_at_the_next_poll() {
    if rerun_with_log(
        "an_empty_download_during_optimization_is_retried_at_the_next_poll",
        OPTIMIZER_STARTED,
    )
    .is_none()
    {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    // The job is always optimizing. The first download leaves an empty
    // file, as Freerouting does before it has published a board; the
    // second writes the board.
    let script = temp.path().join("server.sh");
    std::fs::write(
        &script,
        format!(
            r#"n=0; downloads=0
while read -r line; do
  n=$((n+1))
  case "$line" in
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *get_job_details*) result='{{"state":"RUNNING"}}' ;;
    *download_job_output_to_local_file*)
      downloads=$((downloads+1)); echo "$downloads" > '{count}'
      if [ "$downloads" -eq 1 ]; then : > '{output}'; else printf '(session board)' > '{output}'; fi
      result='{{}}' ;;
    *cancel_job*) result='{{}}'; last=1 ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$n" "$result"
  if [ -n "${{last:-}}" ]; then exit 0; fi
done
"#,
            tools = conforming_tools_list(),
            output = temporary.display(),
            count = temp.path().join("downloads").display(),
        ),
    )
    .unwrap();
    // exec: the client's child is the script itself, so close() can reap it.
    let mut client = scripted_client(&format!("exec sh '{}'", script.display()));
    let settings = RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: Some(0),
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: None,
        poll_interval: Duration::from_millis(10),
        overall_timeout: Duration::from_secs(30),
    };

    let evidence = timeout(
        Duration::from_secs(20),
        run_state_machine(&mut client, &dsn, &temporary, &settings, Instant::now()),
    )
    .await
    .expect("the scripted job ends")
    .expect("the board from the second download is kept");
    client.close().await;

    assert_eq!(evidence.final_state, "OPTIMIZATION_STOPPED");
    assert_eq!(
        evidence.poll_count, 2,
        "the empty first download must not end the job"
    );
    assert_eq!(
        std::fs::read_to_string(&temporary).unwrap(),
        "(session board)"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("downloads"))
            .unwrap()
            .trim(),
        "2",
        "one download a poll, also at the optimizer bound"
    );
}

/// At the optimizer bound a download Freerouting refuses ends the call
/// with its error. Before the bound the same refusal is only retried at
/// the next poll, so the call would otherwise poll on to the overall
/// timeout and answer an older board.
#[cfg(unix)]
#[tokio::test]
async fn a_refused_download_at_the_optimizer_bound_ends_the_call() {
    if rerun_with_log(
        "a_refused_download_at_the_optimizer_bound_ends_the_call",
        OPTIMIZER_STARTED,
    )
    .is_none()
    {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    // The job is always optimizing and every download is refused.
    let script = temp.path().join("server.sh");
    std::fs::write(
        &script,
        format!(
            r#"n=0; downloads=0
while read -r line; do
  n=$((n+1))
  case "$line" in
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *get_job_details*) result='{{"state":"RUNNING"}}' ;;
    *download_job_output_to_local_file*)
      downloads=$((downloads+1)); echo "$downloads" > '{count}'
      result='{{"isError":true,"content":[{{"type":"text","text":"The job hasnt started yet"}}]}}' ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$n" "$result"
done
"#,
            tools = conforming_tools_list(),
            count = temp.path().join("downloads").display(),
        ),
    )
    .unwrap();
    // exec: the client's child is the script itself, so close() can reap it.
    let mut client = scripted_client(&format!("exec sh '{}'", script.display()));
    let settings = RouteSettings {
        optimize_seconds: Some(0),
        ..quick_poll_settings()
    };

    let outcome = timeout(
        Duration::from_secs(5),
        run_state_machine(&mut client, &dsn, &temporary, &settings, Instant::now()),
    )
    .await;
    client.close().await;

    let error = outcome
        .expect("the refused download ends the call")
        .expect_err("the call answers the refusal");
    assert!(
        format!("{error:#}").contains("The job hasnt started yet"),
        "{error:#}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("downloads"))
            .unwrap()
            .trim(),
        "1",
        "the call ends at the first refusal"
    );
}

/// A Freerouting server scripted in sh whose job is `RUNNING` until it has
/// been polled `polls` times, then `COMPLETED`; it exits after the download
/// that follows. Download number n writes the board `(board n)` to
/// `temporary`, except download number `bad.0` (0 for none), which `bad.1`
/// makes `empty` (Freerouting has published nothing yet and, as 2.5.0
/// does, leaves the file empty; 2.6.0 writes none, and the call treats
/// both as no board) or `error` (the download is refused). Every poll,
/// download and `cancel_job` is logged to `calls` by name. `on_completed`
/// is a shell command run when the server first answers `COMPLETED`.
#[cfg(unix)]
fn publishing_server(
    temp: &Path,
    polls: usize,
    bad: (usize, &str),
    temporary: &Path,
    calls: &Path,
    on_completed: &str,
) -> LocalMcpClient {
    let script = temp.join("server.sh");
    std::fs::write(
        &script,
        format!(
            r#"n=0; polled=0; downloaded=0
while read -r line; do
  n=$((n+1))
  case "$line" in
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *get_job_details*)
      echo poll >> '{calls}'
      polled=$((polled+1))
      state=RUNNING
      if [ "$polled" -ge {polls} ]; then state=COMPLETED; {on_completed}; fi
      result='{{"state":"'$state'"}}' ;;
    *download_job_output_to_local_file*)
      echo download >> '{calls}'
      downloaded=$((downloaded+1))
      if [ "$polled" -ge {polls} ]; then last=1; fi
      result='{{}}'
      if [ "$downloaded" -eq {bad_download} ] && [ '{bad_kind}' = empty ]; then : > '{output}'
      elif [ "$downloaded" -eq {bad_download} ] && [ '{bad_kind}' = error ]; then
        result='{{"isError":true,"content":[{{"type":"text","text":"The job hasnt started yet"}}]}}'
      else printf '(board %s)' "$downloaded" > '{output}'; fi ;;
    *cancel_job*) echo cancel >> '{calls}'; result='{{}}' ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$n" "$result"
  if [ -n "${{last:-}}" ]; then exit 0; fi
done
"#,
            tools = conforming_tools_list(),
            calls = calls.display(),
            output = temporary.display(),
            bad_download = bad.0,
            bad_kind = bad.1,
            on_completed = on_completed,
        ),
    )
    .unwrap();
    // exec: the client's child is the script itself, so close() can reap it.
    scripted_client(&format!("exec sh '{}'", script.display()))
}

#[cfg(unix)]
fn calls_made(calls: &Path) -> Vec<String> {
    std::fs::read_to_string(calls)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// The scratch files of a call whose temporary SES is `temporary`.
fn scratch_for(temporary: &Path) -> Scratch {
    Scratch {
        temporary: temporary.to_path_buf(),
        held: held_board_path(temporary),
        keep_temporary: false,
        keep_held: false,
    }
}

/// Runs the state machine against [`publishing_server`] until the job ends.
/// Returns its answer, what the loop held for the overall timeout, and the
/// calls the server logged. The server's board file is `board.ses.tmp` in
/// `temp`.
#[cfg(unix)]
async fn run_to_the_end(
    temp: &Path,
    polls: usize,
    bad: (usize, &str),
) -> (RouteEvidence, HeldBoard, Vec<String>) {
    run_to_the_end_then(temp, polls, bad, ":").await
}

/// [`run_to_the_end`] with a shell command the server runs when it first
/// answers `COMPLETED`.
#[cfg(unix)]
async fn run_to_the_end_then(
    temp: &Path,
    polls: usize,
    bad: (usize, &str),
    on_completed: &str,
) -> (RouteEvidence, HeldBoard, Vec<String>) {
    let dsn = temp.join("board.dsn");
    let temporary = temp.join("board.ses.tmp");
    let calls = temp.join("calls.log");
    // A stand-in: the server never reads the DSN, only its path is sent.
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let mut client = publishing_server(temp, polls, bad, &temporary, &calls, on_completed);
    let mut held = HeldBoard::default();
    let evidence = timeout(
        Duration::from_secs(10),
        super::run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &quick_poll_settings(),
            &Map::new(),
            None,
            Instant::now(),
            &mut held,
        ),
    )
    .await
    .expect("the job ends")
    .expect("the call answers");
    client.close().await;
    (evidence, held, calls_made(&calls))
}

/// The call takes the board Freerouting has published at every poll while
/// the job runs, holds the latest apart from the job's own output, and
/// does not stop the job.
#[cfg(unix)]
#[tokio::test]
async fn the_board_is_taken_at_every_poll_and_the_latest_is_held() {
    let temp = tempfile::tempdir().unwrap();
    let (evidence, held, calls) = run_to_the_end(temp.path(), 4, (0, "")).await;

    assert_eq!(evidence.final_state, "COMPLETED");
    let taken = held.evidence.expect("a board was taken");
    assert_eq!(taken.final_state, OVERALL_TIMEOUT);
    assert_eq!(taken.poll_count, 3, "the board of the last poll that ran");
    let temporary = temp.path().join("board.ses.tmp");
    assert_eq!(
        std::fs::read_to_string(held_board_path(&temporary)).unwrap(),
        "(board 3)"
    );
    // The completed job's own download is the one the call returns.
    assert_eq!(std::fs::read_to_string(&temporary).unwrap(), "(board 4)");
    assert_eq!(
        calls,
        [
            "poll", "download", "poll", "download", "poll", "download", "poll", "download"
        ],
        "no cancel_job"
    );
}

/// Before any board is held, Freerouting answers an empty download (it has
/// published nothing yet) or refuses one (the job has not started, say):
/// the call polls on, takes the board at the next poll, and the call is
/// not failed.
#[cfg(unix)]
#[tokio::test]
async fn an_empty_or_failed_first_download_is_retried_at_the_next_poll() {
    for kind in ["empty", "error"] {
        let temp = tempfile::tempdir().unwrap();
        let (evidence, held, _) = run_to_the_end(temp.path(), 3, (1, kind)).await;

        assert_eq!(evidence.final_state, "COMPLETED", "{kind}");
        assert_eq!(held.evidence.expect("a board").poll_count, 2, "{kind}");
        let temporary = temp.path().join("board.ses.tmp");
        assert_eq!(
            std::fs::read_to_string(held_board_path(&temporary)).unwrap(),
            "(board 2)",
            "{kind}"
        );
    }
}

/// An empty or refused download after a board was taken leaves that board
/// held, whole, as the latest.
#[cfg(unix)]
#[tokio::test]
async fn a_later_empty_or_failed_download_leaves_the_earlier_board_held() {
    for kind in ["empty", "error"] {
        let temp = tempfile::tempdir().unwrap();
        // Downloads 1 and 2 at polls 1 and 2, download 3 at poll 3 is bad.
        let (evidence, held, calls) = run_to_the_end(temp.path(), 4, (3, kind)).await;

        assert_eq!(evidence.final_state, "COMPLETED", "{kind}");
        assert_eq!(held.evidence.expect("a board").poll_count, 2, "{kind}");
        let temporary = temp.path().join("board.ses.tmp");
        assert_eq!(
            std::fs::read_to_string(held_board_path(&temporary)).unwrap(),
            "(board 2)",
            "{kind}"
        );
        assert_eq!(
            calls.iter().filter(|call| *call == "download").count(),
            4,
            "{kind}: {calls:?}"
        );
    }
}

/// A job that has ended by itself is reported as it ended, and no board is
/// taken from it.
#[cfg(unix)]
#[tokio::test]
async fn a_job_completed_at_the_first_poll_takes_no_board() {
    let temp = tempfile::tempdir().unwrap();
    let (evidence, held, calls) = run_to_the_end(temp.path(), 1, (0, "")).await;

    assert_eq!(evidence.final_state, "COMPLETED");
    assert!(held.evidence.is_none());
    assert_eq!(calls, ["poll", "download"]);
}

/// A board that cannot be held (a directory is where it should go) is not
/// a board taken: no evidence is kept for it, the reason is, and the call
/// polls on to the job's own output.
#[cfg(unix)]
#[tokio::test]
async fn a_board_that_cannot_be_held_is_not_taken() {
    let temp = tempfile::tempdir().unwrap();
    let temporary = temp.path().join("board.ses.tmp");
    std::fs::create_dir(held_board_path(&temporary)).unwrap();
    let (evidence, held, calls) = run_to_the_end(temp.path(), 3, (0, "")).await;

    assert_eq!(evidence.final_state, "COMPLETED");
    assert!(held.evidence.is_none());
    let reason = held.failure.expect("why no board was held");
    assert!(
        reason.starts_with("the downloaded board could not be held: "),
        "{reason}"
    );
    assert_eq!(
        calls,
        ["poll", "download", "poll", "download", "poll", "download"],
        "a download at every poll, the call polling on"
    );
    assert_eq!(std::fs::read_to_string(&temporary).unwrap(), "(board 3)");
}

/// The job outlives the overall timeout: the last board taken is what the
/// call returns, in place for the checks, and the held file is gone.
#[cfg(unix)]
#[tokio::test]
async fn the_board_taken_is_returned_when_the_overall_timeout_ends_the_job() {
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    let calls = temp.path().join("calls.log");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    // Never ends by itself.
    let mut client = publishing_server(temp.path(), 1_000_000, (0, ""), &temporary, &calls, ":");
    let started = Instant::now();
    let mut held = HeldBoard::default();
    let outcome = timeout(
        Duration::from_millis(500),
        super::run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &quick_poll_settings(),
            &Map::new(),
            None,
            started,
            &mut held,
        ),
    )
    .await;
    // As route_local does: the child is gone before the board is moved.
    client.close().await;
    assert!(outcome.is_err(), "the overall timeout ends the call");
    let elapsed_at_the_take = held
        .evidence
        .as_ref()
        .expect("a board was taken")
        .elapsed_seconds;

    // Alive until the end, as in route_local, which delivers the board first.
    let mut scratch = scratch_for(&temporary);
    let evidence = board_at_overall_timeout(
        held,
        &mut scratch,
        started.elapsed(),
        Duration::from_millis(500),
    )
    .expect("the board taken is the answer");
    assert_eq!(evidence.final_state, OVERALL_TIMEOUT);
    // The time is that of the timeout, not of the last take.
    assert!(
        evidence.elapsed_seconds >= 0.5 && evidence.elapsed_seconds > elapsed_at_the_take,
        "{} after {elapsed_at_the_take} at the take",
        evidence.elapsed_seconds
    );
    // The board of a later poll than the first, and the latest but the
    // download the timeout may have cut off.
    let calls = calls_made(&calls);
    let downloads = calls.iter().filter(|call| *call == "download").count();
    let board = std::fs::read_to_string(&temporary).unwrap();
    let number: usize = board
        .strip_prefix("(board ")
        .and_then(|rest| rest.strip_suffix(')'))
        .and_then(|number| number.parse().ok())
        .unwrap_or_else(|| panic!("not a board: {board}"));
    assert!(number >= 2 && number + 1 >= downloads, "{board}, {calls:?}");
    assert!(!held_board_path(&temporary).exists());
    assert!(!calls.contains(&"cancel".to_string()), "{calls:?}");
}

/// The overall timeout fires while `cancel_job` is awaited at the optimizer
/// bound: the board downloaded at the bound is the answer, not the board
/// held from the poll before.
#[cfg(unix)]
#[tokio::test]
async fn a_timeout_while_cancel_job_is_awaited_returns_the_board_of_the_bound() {
    let Some(log) = rerun_with_log(
        "a_timeout_while_cancel_job_is_awaited_returns_the_board_of_the_bound",
        "",
    ) else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    let calls = temp.path().join("calls.log");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    // The job routes at the first poll and optimizes from the second.
    // Download n writes `(board n)`; cancel_job is never answered.
    let script = temp.path().join("server.sh");
    std::fs::write(
        &script,
        format!(
            r#"n=0; polled=0; downloaded=0
while read -r line; do
  n=$((n+1))
  case "$line" in
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *get_job_details*)
      polled=$((polled+1))
      if [ "$polled" -eq 2 ]; then printf '%s' "{optimizer_started}" >> '{log}'; fi
      result='{{"state":"RUNNING"}}' ;;
    *download_job_output_to_local_file*)
      echo download >> '{calls}'
      downloaded=$((downloaded+1))
      printf '(board %s)' "$downloaded" > '{output}'
      result='{{}}' ;;
    *cancel_job*) echo cancel >> '{calls}'; continue ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$n" "$result"
done
"#,
            tools = conforming_tools_list(),
            calls = calls.display(),
            output = temporary.display(),
            log = log.display(),
            optimizer_started = OPTIMIZER_STARTED,
        ),
    )
    .unwrap();
    // exec: the client's child is the script itself, so close() can reap it.
    let mut client = scripted_client(&format!("exec sh '{}'", script.display()));
    let settings = RouteSettings {
        optimize_seconds: Some(0),
        ..quick_poll_settings()
    };
    let started = Instant::now();
    let mut held = HeldBoard::default();
    let outcome = timeout(
        Duration::from_millis(500),
        super::run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &settings,
            &Map::new(),
            None,
            started,
            &mut held,
        ),
    )
    .await;
    client.close().await;
    assert!(outcome.is_err(), "the overall timeout ends the call");
    assert_eq!(calls_made(&calls), ["download", "download", "cancel"]);

    // Alive until the end, as in route_local, which delivers the board first.
    let mut scratch = scratch_for(&temporary);
    let evidence = board_at_overall_timeout(
        held,
        &mut scratch,
        started.elapsed(),
        Duration::from_millis(500),
    )
    .expect("the board of the bound is the answer");
    assert_eq!(evidence.final_state, OVERALL_TIMEOUT);
    assert_eq!(evidence.poll_count, 2, "the poll that reached the bound");
    assert_eq!(std::fs::read_to_string(&temporary).unwrap(), "(board 2)");
    drop(scratch);
    assert!(!held_board_path(&temporary).exists());
}

/// With no board taken, the overall timeout is the error it always was.
#[test]
fn without_a_board_taken_the_overall_timeout_is_an_error() {
    let temp = tempfile::tempdir().unwrap();
    let temporary = temp.path().join("board.ses.tmp");

    let error = board_at_overall_timeout(
        HeldBoard::default(),
        &mut scratch_for(&temporary),
        Duration::from_secs(900),
        Duration::from_secs(900),
    )
    .unwrap_err();

    assert!(error.is::<NoBoardAtTimeout>());
    assert_eq!(
        error.to_string(),
        "Freerouting MCP job exceeded the overall timeout of 900 seconds and no board was held"
    );
}

#[cfg(unix)]
#[test]
fn served_route_blocks_at_the_overall_timeout_without_a_board() {
    use copperpour_tool_api::test_support::{RecordingCaptureSink, result_json, served_call};

    let temp = tempfile::tempdir().unwrap();
    let jar = super::super::test_java_25_jar(temp.path());
    let dsn = temp.path().join("board.dsn");
    std::fs::write(
        &dsn,
        include_bytes!("../../../../../copperpour-core/tests/fixtures/specctra_stock_roundrect.native-kicad-10.dsn"),
    )
    .unwrap();
    let ses = temp.path().join("board.ses");
    // The job keeps running and each download returns an empty file. The
    // job comes wrapped, as Freerouting sends it.
    let server = running_job_server(1_000_000, 0, "0")
        .replace(r#"printf '(session board %s)' "$downloaded""#, ":")
        .replace(
            r#"{"state":"'$state'"}"#,
            r#"{"content":[{"type":"text","text":"{\"status\":200,\"contentType\":\"application/json\",\"body\":{\"state\":\"'$state'\",\"stage\":\"ROUTING\",\"current_pass\":0}}"}],"isError":false}"#,
        );
    let (result, captured) = with_fake_java_timings(
        temp.path(),
        &server,
        TestTimings {
            poll_interval: Some(Duration::from_millis(10)),
            overall_timeout: Some(Duration::from_millis(500)),
            shutdown_timeout: Some(Duration::from_millis(400)),
        },
        async {
            let handler = crate::test_handler(crate::tools::ServerConfig {
                eager_toolsets: true,
                ..Default::default()
            })
            .await
            .unwrap();
            let sink = RecordingCaptureSink::install(&handler);
            let result = served_call(
                &handler,
                "route_specctra_dsn",
                json!({
                    "dsn_path": dsn, "ses_output_path": ses, "jar_path": jar,
                    "overall_timeout_seconds": 10
                }),
            )
            .await;
            (result, sink.captured())
        },
    );

    let body = result_json(&result);
    assert!(result.is_error, "{body}");
    assert_eq!(body["error"]["kind"], "plan_blocked", "{body}");
    assert_eq!(body["error"]["operation"], "route_specctra_dsn");
    let reason = body["error"]["reasons"][0].as_str().unwrap();
    assert!(reason.contains("overall timeout of 10 seconds"), "{reason}");
    assert!(
        reason.contains(
            "Freerouting had published no board; the job was last seen running, stage \
                 routing, pass 0"
        ),
        "{reason}"
    );
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("No SES was delivered"), "{message}");
    assert!(message.contains("overall_timeout_seconds"), "{message}");
    assert!(message.contains("new ses_output_path"), "{message}");
    assert!(message.contains("last stderr line"), "{message}");
    let log = temp.path().join("board.freerouting.log");
    assert!(message.contains(&log.display().to_string()), "{message}");
    assert!(
        std::fs::read_to_string(log)
            .unwrap()
            .contains("banner line 1")
    );
    assert!(!ses.exists());
    assert!(temporary_ses_left(temp.path()).is_empty());
    assert!(captured.is_empty(), "{captured:?}");
}

/// A board held that cannot be moved to where the checks read it stays where
/// it is: the error says so and names it, and the scratch files left when
/// the call ends are that board alone. It is not the reason of an earlier
/// download, nor the bare timeout error.
#[cfg(unix)]
#[tokio::test]
async fn a_board_that_cannot_be_moved_at_the_overall_timeout_stays_and_is_named() {
    let temp = tempfile::tempdir().unwrap();
    let (_, mut held, _) = run_to_the_end(temp.path(), 3, (0, "")).await;
    assert!(held.evidence.is_some());
    held.failure = Some("an earlier download failed".to_string());
    let board = held_board_path(&temp.path().join("board.ses.tmp"));
    // A directory where the board should go: the rename is refused.
    let blocked = temp.path().join("blocked");
    std::fs::create_dir(&blocked).unwrap();
    let mut scratch = Scratch {
        temporary: blocked,
        held: board.clone(),
        keep_temporary: false,
        keep_held: false,
    };

    let error = board_at_overall_timeout(
        held,
        &mut scratch,
        Duration::from_secs(30),
        Duration::from_secs(30),
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(super::super::routing_failed(error).is_err());
    drop(scratch);

    assert!(
        message.starts_with("Freerouting MCP job exceeded the overall timeout of 30 seconds")
            && message.contains("the board held could not be moved")
            && message.contains(&board.display().to_string())
            && !message.contains("an earlier download failed"),
        "{message}"
    );
    assert_eq!(std::fs::read_to_string(&board).unwrap(), "(board 2)");
}

/// why: what Freerouting answered, or that it had published nothing.
#[cfg(unix)]
#[tokio::test]
async fn the_error_without_a_board_says_why_the_last_download_failed() {
    for (kind, reason) in [
        ("error", "The job hasnt started yet"),
        ("empty", "had published no board"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        // The job completes at the second poll: one download while it ran.
        let (_, held, _) = run_to_the_end(temp.path(), 2, (1, kind)).await;
        assert!(held.evidence.is_none(), "{kind}");
        let temporary = temp.path().join("board.ses.tmp");

        let error = board_at_overall_timeout(
            held,
            &mut scratch_for(&temporary),
            Duration::from_secs(30),
            Duration::from_secs(30),
        )
        .unwrap_err()
        .to_string();

        assert!(
            error.starts_with("Freerouting MCP job exceeded the overall timeout of 30 seconds")
                && error.contains(reason),
            "{kind}: {error}"
        );
    }
}

/// The held board carries the unrouted count and the activity the job's
/// log gave when it was taken. Run in a child process, since
/// `FREEROUTING_LOG` is process-wide.
#[cfg(unix)]
#[tokio::test]
async fn the_held_board_carries_the_log_as_it_stood_when_it_was_taken() {
    let Some(log) = rerun_with_log(
        "the_held_board_carries_the_log_as_it_stood_when_it_was_taken",
        // The tag is the first six characters of the scripted job's id.
        "2026-10-29 17:52:38.000 INFO   [JOB123] Auto-routing pass #29 on board 'a' was completed in 17.53 seconds with score 944.89 (5 unrouted and 0 violations), using 1.00 CPU seconds.\n",
    ) else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    // The next pass reaches the log when the job completes, after the last
    // board was taken: the call's own answer counts it, the held board does not.
    let later = format!(
        "printf '%s\\n' \"2026-10-29 17:52:39.000 INFO   [JOB123] Auto-routing pass #30 on board 'a' was completed in 17.53 seconds with score 950.12 (3 unrouted and 0 violations), using 1.00 CPU seconds.\" >> '{}'",
        log.display()
    );
    let (evidence, held, _) = run_to_the_end_then(temp.path(), 3, (0, ""), &later).await;

    assert_eq!(evidence.unrouted, Some(3), "the job's own answer");
    let taken = held.evidence.expect("a board was taken");
    assert_eq!(taken.unrouted, Some(5));
    assert_eq!(
        taken.last_activity.as_deref(),
        Some("pass 29: 5 unrouted, 0 violations")
    );
}

/// Runs the test `name` again in a child process whose `FREEROUTING_LOG`
/// holds `log`. In the parent it returns `None` once the child has
/// passed; in the child, the path of the log.
#[cfg(unix)]
fn rerun_with_log(name: &str, log: &str) -> Option<PathBuf> {
    const CHILD: &str = "COPPERPOUR_TEST_FREEROUTING_LOG_HELD_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return Some(PathBuf::from(
            std::env::var_os("FREEROUTING_LOG").expect("parent sets FREEROUTING_LOG"),
        ));
    }
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("freerouting.log");
    std::fs::write(&path, log).unwrap();
    let module = module_path!().split_once("::").expect("crate::module").1;
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{name}"), "--nocapture"])
        .env(CHILD, "1")
        .env("FREEROUTING_LOG", &path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    None
}

/// A `java` script's server, behind [`with_fake_java`], whose job is
/// `RUNNING` until its poll number `completes_at`, after which it exits
/// with the download that follows. Download number n writes the session
/// `(session board n)` (the java wrapper has its own `last`, hence `finished`);
/// download number `hangs_at` (0 for none) waits `hang_for` seconds (or
/// for stdin EOF when `hang_for == "eof"`), writes half a session (and an
/// empty file named after it with `.wrote` added, as proof), and then
/// never answers nor exits.
#[cfg(unix)]
pub(crate) fn running_job_server(completes_at: usize, hangs_at: usize, hang_for: &str) -> String {
    let hang_wait = if hang_for == "eof" {
        "cat >/dev/null".to_string()
    } else {
        format!("sleep {hang_for}")
    };
    format!(
        r#"polled=0; downloaded=0
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"initialize"'*) result='{{"protocolVersion":"2025-06-18"}}' ;;
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *get_job_details*)
      polled=$((polled+1))
      state=RUNNING
      if [ "$polled" -ge {completes_at} ]; then state=COMPLETED; fi
      result='{{"state":"'$state'"}}' ;;
    *download_job_output_to_local_file*)
      downloaded=$((downloaded+1))
      file=$(printf '%s' "$line" | sed -n 's/.*"filePath":"\([^"]*\)".*/\1/p')
      if [ "$downloaded" -eq {hangs_at} ]; then
        {hang_wait}
        printf '(session half' > "$file"
        : > "$file.wrote"
        exec sleep 30
      fi
      if [ "$polled" -ge {completes_at} ]; then finished=1; fi
      printf '(session board %s)' "$downloaded" > "$file"; result='{{}}' ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$result"
  if [ -n "${{finished:-}}" ]; then exit 0; fi
done"#,
        tools = conforming_tools_list(),
    )
}

/// `route_local` for the tests below: a 500 ms overall timeout with fast
/// task-local polls (10 ms) and the given `shutdown_timeout`, and a `java`
/// that serves `server`.
#[cfg(unix)]
fn route_with_a_short_limit(
    temp: &Path,
    server: &str,
    shutdown_timeout: Duration,
) -> (Result<RouteEvidence>, PathBuf) {
    let jar = temp.join("freerouting.jar");
    let dsn = temp.join("board.dsn");
    let ses = temp.join("board.ses");
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let settings = RouteSettings {
        overall_timeout: Duration::from_millis(500),
        ..one_poll_settings()
    };
    let result = with_fake_java_timings(
        temp,
        server,
        TestTimings {
            poll_interval: Some(Duration::from_millis(10)),
            overall_timeout: None,
            shutdown_timeout: Some(shutdown_timeout),
        },
        route_local(&jar, &dsn, &ses, &settings),
    );
    (result, ses)
}

/// Whether a download of [`running_job_server`] wrote its half board: it
/// leaves an empty file named `.wrote` beside the session as proof.
#[cfg(unix)]
fn a_download_wrote(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".wrote")
    })
}

/// A limit of any length returns the last board taken, not the timeout's
/// error (outside tests the least limit is 10 s). A download the limit cuts
/// off, half written, leaves the board taken before it: the call returns
/// that board, whole.
#[cfg(unix)]
#[test]
fn a_download_cut_off_by_the_overall_timeout_leaves_the_earlier_board() {
    let temp = tempfile::tempdir().unwrap();
    // The second download, at the second poll (~10 ms), never answers.
    let server = running_job_server(1_000_000, 2, "0");
    let (result, ses) = route_with_a_short_limit(temp.path(), &server, Duration::from_millis(150));

    let evidence = result.expect("the earlier board is the answer");
    assert_eq!(evidence.final_state, OVERALL_TIMEOUT);
    assert_eq!(evidence.poll_count, 1);
    assert_eq!(std::fs::read_to_string(&ses).unwrap(), "(session board 1)");
    assert_eq!(temporary_ses_left(temp.path()), Vec::<String>::new());
    // The second download did start, so one was cut off.
    assert!(
        a_download_wrote(temp.path()),
        "the second download never started"
    );
}

/// Freerouting is still running when the overall timeout fires, and its
/// download writes half a board only after that. The held board is moved
/// once the child is gone, so the half board does not replace it.
#[cfg(unix)]
#[test]
fn a_download_still_writing_after_the_overall_timeout_does_not_replace_the_board() {
    let temp = tempfile::tempdir().unwrap();
    // The second download waits for stdin EOF (sent when `close` runs at
    // the 500 ms timeout) before writing its half board.
    let server = running_job_server(1_000_000, 2, "eof");
    let (result, ses) = route_with_a_short_limit(temp.path(), &server, Duration::from_millis(700));

    let evidence = result.expect("the earlier board is the answer");
    assert_eq!(evidence.poll_count, 1);
    assert_eq!(std::fs::read_to_string(&ses).unwrap(), "(session board 1)");
    assert_eq!(temporary_ses_left(temp.path()), Vec::<String>::new());
    // The late write did happen, so the board is not whole by luck.
    assert!(
        a_download_wrote(temp.path()),
        "the child never wrote after the timeout"
    );
    // The time at the limit (500 ms), not after the child, which stays for
    // the 700 ms `close` waits (the answer arrives at ~1.2 s).
    assert!(
        (0.5..1.1).contains(&evidence.elapsed_seconds),
        "{}",
        evidence.elapsed_seconds
    );
}

/// Drops `route_local` as soon as the scratch files in `temp` satisfy
/// `ready`, as the transport does to a call whose client has gone, and
/// returns the names found then. `server` is served by the fake `java`.
#[cfg(unix)]
fn cancel_when_scratch(
    temp: &Path,
    server: &str,
    ready: impl Fn(&[String]) -> bool,
) -> Vec<String> {
    let jar = temp.join("freerouting.jar");
    let dsn = temp.join("board.dsn");
    let ses = temp.join("board.ses");
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();
    with_fake_java(temp, server, async {
        let settings = one_poll_settings();
        let route = route_local(&jar, &dsn, &ses, &settings);
        tokio::pin!(route);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            tokio::select! {
                _ = &mut route => panic!("the job ends by itself"),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
            let names = temporary_ses_left(temp);
            if ready(&names) {
                return names;
            }
            assert!(Instant::now() < deadline, "no scratch file: {names:?}");
        }
    })
}

/// A call dropped while the job runs leaves no scratch file, though a
/// board was held.
#[cfg(unix)]
#[test]
fn a_cancelled_call_leaves_no_scratch_file() {
    let temp = tempfile::tempdir().unwrap();
    let before = cancel_when_scratch(
        temp.path(),
        &running_job_server(1_000_000, 0, "0"),
        |names| names.iter().any(|name| name.ends_with(".held.tmp.ses")),
    );

    assert!(!before.is_empty());
    assert!(!temp.path().join("board.ses").exists());
    assert_eq!(temporary_ses_left(temp.path()), Vec::<String>::new());
}

/// A call dropped while a download's request is unanswered, with the
/// temporary SES half written, leaves neither it nor the board held.
#[cfg(unix)]
#[test]
fn a_call_cancelled_during_a_download_leaves_no_temporary_ses() {
    let temp = tempfile::tempdir().unwrap();
    // The second download, at the second poll, writes half a board and
    // never answers.
    let before = cancel_when_scratch(
        temp.path(),
        &running_job_server(1_000_000, 2, "0"),
        |names| names.len() == 2,
    );

    assert_eq!(before.len(), 2, "{before:?}");
    assert!(before.iter().any(|name| name.ends_with(".held.tmp.ses")));
    assert!(!temp.path().join("board.ses").exists());
    assert_eq!(temporary_ses_left(temp.path()), Vec::<String>::new());
}

/// The job completes and its board is routed, but `ses_output_path` has
/// appeared during the run: the routed board is not deleted. The temporary
/// SES stays, whole, and the error names it. The board held earlier is
/// removed.
#[cfg(unix)]
#[test]
fn a_board_that_cannot_be_delivered_stays_in_the_temporary_ses() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let server = running_job_server(2, 0, "0");
    let server = server.replacen(
        "then finished=1;",
        &format!("then finished=1; printf mine > '{}';", ses.display()),
        1,
    );
    assert!(server.contains("printf mine"));

    let error = with_fake_java(
        temp.path(),
        &server,
        route_local(&jar, &dsn, &ses, &one_poll_settings()),
    )
    .unwrap_err();

    let left = temporary_ses_left(temp.path());
    assert_eq!(left.len(), 1, "{left:?}");
    let kept = temp.path().join(&left[0]);
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "(session board 2)");
    assert!(
        format!("{error:#}").contains(&kept.display().to_string()),
        "{error:#}"
    );
    assert_eq!(std::fs::read_to_string(&ses).unwrap(), "mine");
}

/// The job's output cannot be read as text, or does not parse: the routed
/// board stays in the temporary SES, as Freerouting wrote it, and the error
/// names it.
#[cfg(unix)]
#[test]
fn an_output_that_cannot_be_read_or_parsed_stays_in_the_temporary_ses() {
    for (written, bytes, failure) in [
        (
            "(session half",
            b"(session half".as_slice(),
            "parse Freerouting SES output",
        ),
        (r"\377\376", [0xff, 0xfe].as_slice(), "read Freerouting SES"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let jar = temp.path().join("freerouting.jar");
        let dsn = temp.path().join("board.dsn");
        let ses = temp.path().join("board.ses");
        std::fs::write(&jar, "not a jar").unwrap();
        std::fs::write(&dsn, "(pcb board)").unwrap();
        let server = running_job_server(2, 0, "0").replace(
            r#"'(session board %s)' "$downloaded""#,
            &format!("'{written}'"),
        );
        assert!(server.contains(written), "{failure}");

        let error = with_fake_java(
            temp.path(),
            &server,
            route_local(&jar, &dsn, &ses, &one_poll_settings()),
        )
        .unwrap_err();

        let left = temporary_ses_left(temp.path());
        assert_eq!(left.len(), 1, "{failure}: {left:?}");
        let kept = temp.path().join(&left[0]);
        assert_eq!(std::fs::read(&kept).unwrap(), bytes, "{failure}");
        let error = format!("{error:#}");
        assert!(
            error.contains(failure) && error.contains(&kept.display().to_string()),
            "{failure}: {error}"
        );
        assert!(!ses.exists(), "{failure}");
    }
}

/// A call dropped once the job's output is in hand, before the board is
/// delivered, removes the temporary SES with the other scratch files: only
/// a failure to read, parse or write the board keeps it. The delivery is
/// polled once and dropped: it waits on the file system, at the latest in
/// the read of the board, a sparse file of 64 MiB that takes far longer
/// than the poll.
#[cfg(unix)]
#[tokio::test]
async fn a_call_dropped_before_the_board_is_delivered_removes_the_temporary_ses() {
    let temp = tempfile::tempdir().unwrap();
    let temporary = temp.path().join("board.ses.tmp");
    let ses = temp.path().join("board.ses");
    std::fs::File::create(&temporary)
        .unwrap()
        .set_len(64 << 20)
        .unwrap();
    let mut scratch = scratch_for(&temporary);

    let outcome = timeout(
        Duration::ZERO,
        deliver_routed_board(&mut scratch, &temporary, &ses),
    )
    .await;
    drop(scratch);

    assert!(outcome.is_err(), "the delivery was cut off");
    assert!(!temporary.exists());
    assert!(!ses.exists());
}

/// A job that ends before the overall timeout returns its own output, and
/// the board held from the earlier poll is removed.
#[cfg(unix)]
#[test]
fn the_held_board_is_removed_when_the_job_ends_first() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();

    let evidence = with_fake_java(
        temp.path(),
        &running_job_server(2, 0, "0"),
        route_local(&jar, &dsn, &ses, &one_poll_settings()),
    )
    .expect("the job completes");

    assert_eq!(evidence.final_state, "COMPLETED");
    assert_eq!(
        std::fs::read_to_string(&ses).unwrap(),
        "(session board 2)",
        "the job's own output, not the board taken at the first poll"
    );
    assert_eq!(temporary_ses_left(temp.path()), Vec::<String>::new());
}

/// A board of the running job is left in the temporary SES (the rename
/// that holds it fails: a directory is where it should go), and the job
/// then completes with a final download that answers OK and writes no
/// file. The call fails as it does for any job whose output is missing,
/// "Freerouting did not create ...": the left board is removed before the
/// final download and not delivered as the completed job's output.
#[cfg(unix)]
#[test]
fn a_board_left_by_the_running_job_is_not_the_output_of_the_completed_job() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();
    // Download 1 writes a board and makes its holding place a directory;
    // download 2, of the completed job, writes nothing.
    let server = running_job_server(2, 0, "0").replacen(
        r#"printf '(session board %s)' "$downloaded" > "$file";"#,
        r#"if [ "$downloaded" -eq 1 ]; then unique=${file##*copperpour-}; mkdir "${file%/*}/.copperpour-${unique%.tmp.ses}.held.tmp.ses"; printf '(session board 1)' > "$file"; fi;"#,
        1,
    );
    assert!(server.contains("mkdir"));

    let error = with_fake_java(
        temp.path(),
        &server,
        route_local(&jar, &dsn, &ses, &one_poll_settings()),
    )
    .expect_err("the board of the running job is not the job's output");

    let error = format!("{error:#}");
    assert!(error.contains("Freerouting did not create "), "{error}");
    assert!(!ses.exists(), "the left board was delivered");
}

/// A Freerouting server scripted in sh that takes the job settings,
/// answers `get_effective_settings` with `effective`, and logs the name of
/// each tool called to `calls`, the `update_job_settings` request to `sent`.
#[cfg(unix)]
fn settings_server(temp: &Path, effective: Value) -> (LocalMcpClient, PathBuf, PathBuf) {
    settings_server_reading_back(temp, Some(effective), Duration::ZERO)
}

/// [`settings_server`], without `get_effective_settings` when `effective`
/// is None, answering it after `delay`.
#[cfg(unix)]
fn settings_server_reading_back(
    temp: &Path,
    effective: Option<Value>,
    delay: Duration,
) -> (LocalMcpClient, PathBuf, PathBuf) {
    let read_back = effective.is_some();
    let temporary = temp.join("board.ses.tmp");
    let sent = temp.join("sent.json");
    let calls = temp.join("calls.log");
    let mut tools = conforming_tools_list();
    let by_path = tools["tools"][3]["inputSchema"].clone();
    let names: &[&str] = if read_back {
        &["update_job_settings", "get_effective_settings"]
    } else {
        &["update_job_settings"]
    };
    for name in names {
        tools["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": name, "inputSchema": by_path }));
    }
    // Freerouting 2.5.0 answers get_effective_settings with the settings
    // as JSON text.
    let effective = json!({ "content": [{ "type": "text", "text": json!({
        "status": 200,
        "contentType": "application/json",
        "body": effective.unwrap_or_default()
    }).to_string() }] });
    let script = temp.join("server.sh");
    std::fs::write(
        &script,
        format!(
            r#"n=0
while read -r line; do
  n=$((n+1))
  tool=$(printf '%s' "$line" | sed -n 's/.*"name":"\([a-z_]*\)".*/\1/p')
  printf '%s\n' "${{tool:-tools/list}}" >> '{calls}'
  case "$line" in
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *update_job_settings*) printf '%s\n' "$line" > '{sent}'; result='{{}}' ;;
    *get_effective_settings*) sleep {delay}; result='{effective}' ;;
    *get_job_details*) result='{{"state":"COMPLETED"}}' ;;
    *download_job_output_to_local_file*) printf '(session board)' > '{output}'; result='{{}}'; last=1 ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$n" "$result"
  if [ -n "${{last:-}}" ]; then exit 0; fi
done
"#,
            sent = sent.display(),
            calls = calls.display(),
            output = temporary.display(),
            delay = delay.as_secs_f64(),
        ),
    )
    .unwrap();
    let client = scripted_client(&format!("exec sh '{}'", script.display()));
    (client, sent, calls)
}

/// `max_passes` named on top of a `router_settings` that also sets it,
/// a misspelt key and a scoring value.
#[cfg(unix)]
fn merged_settings() -> RouteSettings {
    RouteSettings {
        max_passes: Some(7),
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: None,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: json!({
            "autorouter": { "max_passes": 99, "max_threads": 4, "max_pases": 3 },
            "scoring": { "via_costs": 80 }
        })
        .as_object()
        .cloned(),
        poll_interval: Duration::from_millis(10),
        overall_timeout: Duration::from_secs(30),
    }
}

/// Freerouting kept max_passes but dropped the misspelt key and replaced
/// via_costs: the call fails naming both, and the job is never started.
#[cfg(unix)]
#[tokio::test]
async fn settings_freerouting_did_not_apply_are_refused_before_start_job() {
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let (mut client, sent, calls) = settings_server(
        temp.path(),
        json!({
            "autorouter": { "max_passes": 7, "max_threads": 4 },
            "scoring": { "via_costs": 50 }
        }),
    );

    let error = timeout(
        Duration::from_secs(20),
        run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &merged_settings(),
            Instant::now(),
        ),
    )
    .await
    .expect("the refusal comes before any poll")
    .expect_err("settings that did not take are refused");
    client.close().await;

    let message = format!("{error:#}");
    assert!(message.contains("nothing was routed"), "{message}");
    assert!(
        message.contains("autorouter.max_pases: not a Freerouting setting"),
        "{message}"
    );
    assert!(
        message.contains("scoring.via_costs: sent 80, effective 50"),
        "{message}"
    );
    assert!(!message.contains("max_threads"), "{message}");
    // With context added on top, the type is still found.
    let refusal = super::super::routing_failed(error.context("Freerouting stderr: noise"))
        .expect("a refusal the caller can fix, not a handler error");
    assert_eq!(
        crate::mcp::error::extract_error_kind(&refusal).as_deref(),
        Some("invalid_argument")
    );
    let crate::mcp::protocol::ToolContent::Text { text } = &refusal.content[0] else {
        panic!("structured error must be text JSON");
    };
    let body: Value = serde_json::from_str(text).unwrap();
    assert_eq!(body["error"]["field"], "router_settings", "{body}");
    assert_eq!(
        body["error"]["reason"],
        "autorouter.max_pases: not a Freerouting setting; scoring.via_costs: sent 80, effective 50",
        "{body}"
    );
    let request: Value = serde_json::from_str(&std::fs::read_to_string(&sent).unwrap()).unwrap();
    assert_eq!(
        request["params"]["arguments"]["body"],
        json!({
            "autorouter": { "max_passes": 7, "max_threads": 4, "max_pases": 3 },
            "scoring": { "via_costs": 80 }
        })
    );
    let calls = std::fs::read_to_string(&calls).unwrap();
    assert!(calls.contains("get_effective_settings"), "{calls}");
    assert!(!calls.contains("start_job"), "{calls}");
    assert!(!temporary.exists());
}

/// Every setting sent found with its value among the effective ones (3
/// echoed as 3.0 included): the job runs, with Freerouting's warnings.
#[cfg(unix)]
#[tokio::test]
async fn router_settings_that_took_are_sent_merged_and_routed() {
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let (mut client, sent, calls) = settings_server(
        temp.path(),
        json!({
            "autorouter": { "max_passes": 7, "max_threads": 4, "max_pases": 3.0 },
            "scoring": { "via_costs": 80, "bend_penalty": 2 },
            "validation_warnings": ["max_threads above the CPU count"]
        }),
    );

    let evidence = timeout(
        Duration::from_secs(20),
        run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &merged_settings(),
            Instant::now(),
        ),
    )
    .await
    .expect("the scripted job ends")
    .expect("the routed board is kept");
    client.close().await;

    let request: Value = serde_json::from_str(&std::fs::read_to_string(&sent).unwrap()).unwrap();
    assert_eq!(
        request["params"]["arguments"]["body"],
        json!({
            "autorouter": { "max_passes": 7, "max_threads": 4, "max_pases": 3 },
            "scoring": { "via_costs": 80 }
        })
    );
    assert!(
        std::fs::read_to_string(&calls)
            .unwrap()
            .contains("start_job")
    );
    assert_eq!(evidence.final_state, "COMPLETED");
    assert!(evidence.settings_checked);
    assert_eq!(
        evidence.settings_warnings,
        [json!("max_threads above the CPU count")]
    );
}

/// Before the job starts, Freerouting reads the whole board to answer
/// get_effective_settings: an answer later than a request's timeout is
/// waited for, and the job runs with its settings checked.
#[cfg(unix)]
#[tokio::test]
async fn effective_settings_answered_after_the_request_timeout_are_waited_for() {
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let asked = json!({ "autorouter": { "max_passes": 7 } });
    let (mut client, _sent, calls) =
        settings_server_reading_back(temp.path(), Some(asked.clone()), GIVEN_UP_AFTER * 5);
    client.gives_up_on = Some(Box::new(|tool| tool == "get_effective_settings"));

    let evidence = timeout(
        Duration::from_secs(20),
        run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &asking_for(Some(asked)),
            Instant::now(),
        ),
    )
    .await
    .expect("the scripted job ends")
    .expect("a late answer to get_effective_settings does not end the job");
    client.close().await;

    assert_eq!(evidence.final_state, "COMPLETED");
    assert!(evidence.settings_checked);
    assert!(
        std::fs::read_to_string(&calls)
            .unwrap()
            .contains("start_job")
    );
}

/// A server without get_effective_settings cannot say what took: the job
/// runs, misspelt key included, and the evidence says it was not checked.
#[cfg(unix)]
#[tokio::test]
async fn settings_that_cannot_be_read_back_are_routed_unchecked() {
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let (mut client, _sent, calls) =
        settings_server_reading_back(temp.path(), None, Duration::ZERO);

    let evidence = timeout(
        Duration::from_secs(20),
        run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &merged_settings(),
            Instant::now(),
        ),
    )
    .await
    .expect("the scripted job ends")
    .expect("the routed board is kept");
    client.close().await;

    let calls = std::fs::read_to_string(&calls).unwrap();
    assert!(!calls.contains("get_effective_settings"), "{calls}");
    assert!(calls.contains("start_job"), "{calls}");
    assert_eq!(evidence.final_state, "COMPLETED");
    assert!(!evidence.settings_checked);
    assert!(evidence.settings_warnings.is_empty());
}

/// Through `route_local`, a Freerouting that names 2.5.0 in its
/// `initialize` answer is refused for the export's classes, and its
/// stderr is not saved: the answer names no log, and the call repeated
/// on a later Freerouting must not find one in the way.
#[cfg(unix)]
#[test]
fn a_release_refusal_reads_initialize_and_leaves_no_log() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let server = running_job_server(1, 0, "0").replace(
        r#"result='{"protocolVersion":"2025-06-18"}'"#,
        r#"result='{"protocolVersion":"2025-06-18","serverInfo":{"name":"Freerouting MCP","version":"2.5.0"}}'"#,
    );
    assert!(server.contains(r#""version":"2.5.0""#), "{server}");
    let settings = RouteSettings {
        router_settings: json!({
            "autorouter": { "ignore_net_classes": ["copperpour_unrouted_0001"] }
        })
        .as_object()
        .cloned(),
        ..one_poll_settings()
    };
    let error = with_fake_java(
        temp.path(),
        &server,
        route_local(&jar, &dsn, &ses, &settings),
    )
    .expect_err("refused");
    let refused = InputRefused::in_error(&error).expect("a typed refusal");
    assert!(
        refused
            .to_string()
            .starts_with("Freerouting 2.5.0 still routes"),
        "{error:#}"
    );
    assert!(!temp.path().join("board.freerouting.log").exists());
    assert!(!ses.exists());
    assert!(temporary_ses_left(temp.path()).is_empty());
}

/// Through `route_local`, behind a `java` that writes its banner to
/// stderr as Freerouting does: the refusal keeps its type, so the tool
/// answers `invalid_argument` and not a handler error. That stderr is not
/// saved: a log would be in the way of the corrected call.
#[cfg(unix)]
#[test]
fn a_settings_refusal_after_freerouting_wrote_to_stderr_is_still_invalid_argument() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let mut tools = conforming_tools_list();
    let by_path = tools["tools"][3]["inputSchema"].clone();
    for name in ["update_job_settings", "get_effective_settings"] {
        tools["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": name, "inputSchema": by_path }));
    }
    let effective = json!({ "content": [{ "type": "text", "text": json!({
        "status": 200,
        "contentType": "application/json",
        "body": { "autorouter": { "max_passes": 7, "max_threads": 4 }, "scoring": { "via_costs": 50 } }
    }).to_string() }] });
    let server = format!(
        r#"while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"initialize"'*) result='{{"protocolVersion":"2025-06-18"}}' ;;
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *get_effective_settings*) result='{effective}' ;;
    *start_job*) printf 'started' > '{started}'; result='{{}}' ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$result"
done"#,
        started = temp.path().join("started").display(),
    );
    let settings = RouteSettings {
        // The least route_local accepts; the refusal comes before any poll.
        poll_interval: Duration::from_secs(2),
        ..merged_settings()
    };

    let error = with_fake_java(
        temp.path(),
        &server,
        route_local(&jar, &dsn, &ses, &settings),
    )
    .expect_err("settings that did not take are refused");

    assert!(!temp.path().join("started").exists());
    assert!(!temp.path().join("board.freerouting.log").exists());
    assert!(!ses.exists());
    assert!(temporary_ses_left(temp.path()).is_empty());
    let refusal = super::super::routing_failed(error)
        .expect("a refusal the caller can fix, not a handler error");
    assert_eq!(
        crate::mcp::error::extract_error_kind(&refusal).as_deref(),
        Some("invalid_argument")
    );
    let crate::mcp::protocol::ToolContent::Text { text } = &refusal.content[0] else {
        panic!("structured error must be text JSON");
    };
    let body: Value = serde_json::from_str(text).unwrap();
    assert_eq!(body["error"]["field"], "router_settings", "{body}");
    assert_eq!(
        body["error"]["reason"],
        "autorouter.max_pases: not a Freerouting setting; scoring.via_costs: sent 80, effective 50",
        "{body}"
    );
}

/// [`super::route_local`] without project rules or a custom rules file,
/// as most tests route. It shadows the glob import, so these tests keep
/// their shape.
async fn route_local(
    jar: &Path,
    dsn: &Path,
    ses_output: &Path,
    settings: &RouteSettings,
) -> Result<RouteEvidence> {
    super::route_local(jar, dsn, ses_output, settings, &Map::new(), None).await
}

/// [`super::run_state_machine`] without project rules or a custom rules
/// file, as most tests run it. It shadows the glob import, like
/// [`route_local`] above. Only the unix tests use it.
#[cfg(unix)]
async fn run_state_machine(
    client: &mut LocalMcpClient,
    dsn: &Path,
    temporary: &Path,
    settings: &RouteSettings,
    started: Instant,
) -> Result<RouteEvidence> {
    super::run_state_machine(
        client,
        dsn,
        temporary,
        settings,
        &Map::new(),
        None,
        started,
        &mut HeldBoard::default(),
    )
    .await
}

/// Only `router_settings`, if any.
fn asking_for(router_settings: Option<Value>) -> RouteSettings {
    RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: None,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: router_settings.and_then(|value| value.as_object().cloned()),
        poll_interval: Duration::from_millis(10),
        overall_timeout: Duration::from_secs(30),
    }
}

#[test]
fn min_track_width_is_read_in_um_but_never_sent_as_a_project_rule() {
    let project = json!({ "board": { "design_settings": { "rules": {
        "min_copper_edge_clearance": 0.5,
        "min_track_width": 0.15
    } } } });
    assert_eq!(project_min_track_width_um(&project), Some(150.0));
    assert_eq!(
        Value::Object(project_route_rules(&project)),
        json!({ "copper_to_edge_clearance_um": 500.0 })
    );
    for unusable in [json!(0.0), json!(-0.1), json!("0.15"), Value::Null] {
        let project = json!({ "board": { "design_settings": { "rules": {
            "min_track_width": unusable
        } } } });
        assert_eq!(project_min_track_width_um(&project), None, "{unusable}");
    }
}

#[test]
fn project_design_rules_become_freerouting_settings_in_um() {
    let project = json!({ "board": { "design_settings": { "rules": {
        "min_copper_edge_clearance": 0.5,
        "min_hole_to_hole": 0.25,
        "min_hole_clearance": 0.0,
        "min_clearance": 0.2
    } } } });
    assert_eq!(
        Value::Object(project_route_rules(&project)),
        json!({ "copper_to_edge_clearance_um": 500.0, "hole_to_hole_um": 250.0 })
    );
    // Below zero, not a number, or absent: Freerouting keeps its default.
    let unusable = json!({ "board": { "design_settings": { "rules": {
        "min_copper_edge_clearance": -0.5,
        "min_hole_to_hole": "0.25"
    } } } });
    assert!(project_route_rules(&unusable).is_empty());
    assert!(project_route_rules(&json!({})).is_empty());
    // Rounded to the micrometre Freerouting takes.
    let fine = json!({ "board": { "design_settings": { "rules": {
        "min_hole_clearance": 0.2504
    } } } });
    assert_eq!(
        Value::Object(project_route_rules(&fine)),
        json!({ "hole_clearance_um": 250.0 })
    );
}

#[test]
fn project_rules_go_under_what_the_caller_asked_for() {
    let project = json!({ "copper_to_edge_clearance_um": 500.0, "hole_to_hole_um": 500.0 });
    let requested = job_settings_body(&asking_for(Some(
        json!({ "copper_to_edge_clearance_um": 300.0 }),
    )));
    // Only the rule the caller left alone is sent from the project, and
    // checked leniently.
    assert_eq!(
        Value::Object(project_only_settings(
            project.as_object().unwrap(),
            &requested
        )),
        json!({ "hole_to_hole_um": 500.0 })
    );
}

/// The JAR does not know `hole_to_hole_um` (Freerouting 2.5.0): the run
/// goes on and says so, and the caller's `hole_clearance_um` replaces the
/// project's.
#[cfg(unix)]
#[tokio::test]
async fn a_project_rule_freerouting_did_not_apply_is_reported_not_refused() {
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let (mut client, sent, calls) = settings_server(
        temp.path(),
        json!({ "copper_to_edge_clearance_um": 500.0, "hole_clearance_um": 200 }),
    );
    let project = json!({
        "copper_to_edge_clearance_um": 500.0,
        "hole_to_hole_um": 250.0,
        "hole_clearance_um": 300.0
    });

    let evidence = timeout(
        Duration::from_secs(20),
        super::run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &asking_for(Some(json!({ "hole_clearance_um": 200 }))),
            project.as_object().unwrap(),
            None,
            Instant::now(),
            &mut HeldBoard::default(),
        ),
    )
    .await
    .expect("the scripted job ends")
    .expect("a project rule the JAR skipped does not refuse the run");
    client.close().await;

    let request: Value = serde_json::from_str(&std::fs::read_to_string(&sent).unwrap()).unwrap();
    assert_eq!(
        request["params"]["arguments"]["body"],
        json!({
            "copper_to_edge_clearance_um": 500.0,
            "hole_to_hole_um": 250.0,
            "hole_clearance_um": 200
        })
    );
    assert_eq!(
        evidence.project_rules_not_applied,
        ["hole_to_hole_um: not a Freerouting setting"]
    );
    assert!(
        std::fs::read_to_string(&calls)
            .unwrap()
            .contains("start_job")
    );
}

/// The project has the same rule: what the caller asked for is still
/// checked strictly, and refused when Freerouting did not apply it.
#[cfg(unix)]
#[tokio::test]
async fn a_requested_setting_over_a_project_rule_is_still_refused_when_not_applied() {
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let (mut client, _sent, calls) =
        settings_server(temp.path(), json!({ "copper_to_edge_clearance_um": 250.0 }));
    let project = json!({ "copper_to_edge_clearance_um": 500.0 });

    let error = timeout(
        Duration::from_secs(20),
        super::run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &asking_for(Some(json!({ "copper_to_edge_clearance_um": 300.0 }))),
            project.as_object().unwrap(),
            None,
            Instant::now(),
            &mut HeldBoard::default(),
        ),
    )
    .await
    .expect("the refusal comes before any poll")
    .expect_err("the caller's setting did not take");
    client.close().await;

    let message = format!("{error:#}");
    assert!(
        message.contains("copper_to_edge_clearance_um: sent 300.0, effective 250.0"),
        "{message}"
    );
    assert!(
        !std::fs::read_to_string(&calls)
            .unwrap()
            .contains("start_job")
    );
}

/// A JAR without `update_job_settings` routes as it did before project
/// rules were sent, and lists each one as not sent. Asked-for settings
/// are still refused there.
#[cfg(unix)]
#[tokio::test]
async fn project_rules_alone_do_not_need_update_job_settings() {
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let script = temp.path().join("server.sh");
    std::fs::write(
        &script,
        format!(
            r#"n=0
while read -r line; do
  n=$((n+1))
  case "$line" in
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *get_job_details*) result='{{"state":"COMPLETED"}}' ;;
    *download_job_output_to_local_file*) printf '(session board)' > '{output}'; result='{{}}'; last=1 ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$n" "$result"
  if [ -n "${{last:-}}" ]; then exit 0; fi
done
"#,
            tools = conforming_tools_list(),
            output = temporary.display(),
        ),
    )
    .unwrap();
    let project = json!({ "copper_to_edge_clearance_um": 500.0 });

    let mut client = scripted_client(&format!("exec sh '{}'", script.display()));
    let evidence = timeout(
        Duration::from_secs(20),
        super::run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &asking_for(None),
            project.as_object().unwrap(),
            None,
            Instant::now(),
            &mut HeldBoard::default(),
        ),
    )
    .await
    .expect("the scripted job ends")
    .expect("project rules alone do not fail the run");
    client.close().await;
    assert_eq!(evidence.final_state, "COMPLETED");
    assert_eq!(
        evidence.project_rules_not_applied,
        ["copper_to_edge_clearance_um: not sent, this Freerouting has no update_job_settings"]
    );

    std::fs::remove_file(&temporary).unwrap();
    let mut client = scripted_client(&format!("exec sh '{}'", script.display()));
    let error = timeout(
        Duration::from_secs(20),
        super::run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &asking_for(Some(json!({ "hole_clearance_um": 200 }))),
            project.as_object().unwrap(),
            None,
            Instant::now(),
            &mut HeldBoard::default(),
        ),
    )
    .await
    .expect("the refusal comes before any poll")
    .expect_err("asked-for settings need update_job_settings");
    client.close().await;
    assert!(
        format!("{error:#}").contains("does not expose update_job_settings"),
        "{error:#}"
    );
}

/// A server whose `tools/list` has `upload_job_kicad_file` when
/// `takes_kicad_files`, which refuses an uploaded `.kicad_dru` with
/// Freerouting's answer when `refuses_rules`. Every call is logged to the
/// returned file as its tool and `filePath`.
#[cfg(unix)]
fn rules_server(
    temp: &Path,
    takes_kicad_files: bool,
    refuses_rules: bool,
) -> (LocalMcpClient, PathBuf) {
    let calls = temp.join("calls.log");
    let mut tools = conforming_tools_list();
    if takes_kicad_files {
        let by_path = tools["tools"][3]["inputSchema"].clone();
        tools["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "upload_job_kicad_file", "inputSchema": by_path }));
    }
    // Freerouting's answer to a .kicad_dru it cannot read (HTTP 400), in a
    // file, as it quotes the file name.
    let rules_answer = temp.join("rules-answer.json");
    let answer = if refuses_rules {
        json!({ "isError": true, "content": [{ "type": "text", "text": json!({
            "status": 400,
            "body": { "error": "Couldn't read the KiCad file 'board.kicad_dru': no rules" }
        }).to_string() }] })
    } else {
        json!({})
    };
    std::fs::write(&rules_answer, answer.to_string()).unwrap();
    let script = temp.join("server.sh");
    std::fs::write(
        &script,
        format!(
            r#"n=0
while read -r line; do
  n=$((n+1))
  tool=$(printf '%s' "$line" | sed -n 's/.*"name":"\([a-z_]*\)".*/\1/p')
  file=$(printf '%s' "$line" | sed -n 's/.*"filePath":"\([^"]*\)".*/\1/p')
  printf '%s %s\n' "${{tool:-tools/list}}" "$file" >> '{calls}'
  case "$line" in
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *upload_job_input_from_local_file*)
      case "$file" in *.kicad_dru) result=$(cat '{rules_answer}') ;; *) result='{{}}' ;; esac ;;
    *get_job_details*) result='{{"state":"COMPLETED"}}' ;;
    *download_job_output_to_local_file*) printf '(session board)' > "$file"; result='{{}}'; last=1 ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$n" "$result"
  if [ -n "${{last:-}}" ]; then exit 0; fi
done
"#,
            calls = calls.display(),
            rules_answer = rules_answer.display(),
        ),
    )
    .unwrap();
    (
        scripted_client(&format!("exec sh '{}'", script.display())),
        calls,
    )
}

/// The project's rules file holding `rules`, as `route_specctra_dsn`
/// reads it beside `temp`'s `board.kicad_pro`.
fn custom_rules_in(temp: &Path, rules: &str) -> CustomRulesFile {
    let project = temp.join("board.kicad_pro");
    std::fs::write(project.with_extension("kicad_dru"), rules).unwrap();
    super::super::custom_rules_beside(&project)
        .unwrap()
        .expect("the rules file parses")
        .expect("the rules file is found")
}

/// A clearance rule binds tracks and vias: a route can break it.
#[cfg(unix)]
const BREAKABLE_RULES: &str = "(version 1)\n(rule \"wide\" (constraint clearance (min 0.3mm)))\n";

/// `run_state_machine` on `board.dsn` in `temp`, with `custom_rules`.
#[cfg(unix)]
async fn route_with_rules(
    temp: &Path,
    client: &mut LocalMcpClient,
    custom_rules: &CustomRulesFile,
) -> Result<RouteEvidence> {
    let dsn = temp.join("board.dsn");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    timeout(
        Duration::from_secs(20),
        super::run_state_machine(
            client,
            &dsn,
            &temp.join("board.ses.tmp"),
            &asking_for(None),
            &Map::new(),
            Some(custom_rules),
            Instant::now(),
            &mut HeldBoard::default(),
        ),
    )
    .await
    .expect("the scripted run ends")
}

/// A JAR that lists `upload_job_kicad_file` is given the rules file
/// unchanged, by its path, after the DSN and before the job starts.
#[cfg(unix)]
#[tokio::test]
async fn a_jar_that_takes_kicad_files_is_given_the_rules_file() {
    let temp = tempfile::tempdir().unwrap();
    let rules = custom_rules_in(temp.path(), BREAKABLE_RULES);
    let (mut client, calls) = rules_server(temp.path(), true, false);
    let evidence = route_with_rules(temp.path(), &mut client, &rules)
        .await
        .expect("the job routes");
    client.close().await;
    assert_eq!(evidence.final_state, "COMPLETED");
    assert!(evidence.project_rules_not_applied.is_empty());
    let calls = calls_made(&calls);
    let at = |call: String| calls.iter().position(|made| *made == call);
    let dsn = at(format!(
        "upload_job_input_from_local_file {}",
        temp.path().join("board.dsn").display()
    ));
    let sent = at(format!(
        "upload_job_input_from_local_file {}",
        rules.path.display()
    ));
    let started = at("start_job ".to_string());
    assert!(dsn.is_some() && dsn < sent && sent < started, "{calls:?}");
}

/// A JAR without `upload_job_kicad_file` would route blind to a rules
/// file a route can break: `plan_blocked`, naming the rule, before a job
/// is created.
#[cfg(unix)]
#[tokio::test]
async fn a_jar_without_kicad_files_is_refused_rules_a_route_can_break() {
    let temp = tempfile::tempdir().unwrap();
    let rules = custom_rules_in(temp.path(), BREAKABLE_RULES);
    let (mut client, calls) = rules_server(temp.path(), false, false);
    let error = route_with_rules(temp.path(), &mut client, &rules)
        .await
        .expect_err("the run is refused");
    client.close().await;
    assert_eq!(calls_made(&calls), ["tools/list "]);
    let refusal = super::super::routing_failed(error).expect("a refusal, not a handler error");
    assert_eq!(
        crate::mcp::error::extract_error_kind(&refusal).as_deref(),
        Some("plan_blocked")
    );
    let crate::mcp::protocol::ToolContent::Text { text } = &refusal.content[0] else {
        panic!("structured error must be text JSON");
    };
    let body: Value = serde_json::from_str(text).unwrap();
    for text in [&body["message"], &body["error"]["reasons"][0]] {
        let text = text.as_str().unwrap();
        assert!(
            text.contains(&format!(
                "this Freerouting cannot take the custom rules file {}",
                rules.path.display()
            )),
            "{body}"
        );
        assert!(
            text.contains("rule 'wide' has a 'clearance' constraint, which a route can break"),
            "{body}"
        );
    }
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .ends_with("Nothing was routed."),
        "{body}"
    );
}

/// Freerouting names its release in `initialize`, as `serverInfo.version`
/// and `serverVersion`; the gate on left-out nets reads it as a number.
#[test]
fn freerouting_names_its_release_in_initialize() {
    let answer = json!({
        "protocolVersion": "2024-11-05",
        "serverName": "Freerouting MCP",
        "serverVersion": "2.5.0",
        "serverInfo": { "name": "Freerouting MCP", "version": "2.6.0" },
    });
    assert_eq!(server_version(&answer).as_deref(), Some("2.6.0"));
    assert_eq!(
        server_version(&json!({ "serverVersion": "2.5.0" })).as_deref(),
        Some("2.5.0")
    );
    assert_eq!(
        server_version(&json!({ "protocolVersion": "2024-11-05" })),
        None
    );
    // A serverInfo.version that names no release does not hide one.
    for info in [json!(null), json!(""), json!("dev"), json!(7)] {
        let answer = json!({ "serverInfo": { "version": info }, "serverVersion": "2.5.0" });
        assert_eq!(
            server_version(&answer).as_deref(),
            Some("2.5.0"),
            "{answer}"
        );
    }
    assert_eq!(
        server_version(&json!({ "serverInfo": { "version": "dev" } })).as_deref(),
        Some("dev")
    );
    for (version, number) in [
        ("2.5.0", Some([2, 5, 0])),
        ("v2.6.0", Some([2, 6, 0])),
        ("2.6", Some([2, 6, 0])),
        ("2.6.1-SNAPSHOT", Some([2, 6, 1])),
        ("2", None),
        ("dev", None),
        ("", None),
    ] {
        assert_eq!(release_number(version), number, "{version}");
    }
}

/// A run that ignores the classes `export_specctra_dsn` left out of
/// routing is refused on a Freerouting known to be older than 2.6.0,
/// before a session is created: its fanout and optimizer would route
/// those nets (#952). 2.6.0, a release that names no version, and a
/// caller's own ignored class are not refused.
#[cfg(unix)]
#[tokio::test]
async fn left_out_nets_are_not_routed_on_a_freerouting_older_than_2_6() {
    let ignoring = |classes: &[&str]| {
        asking_for(Some(
            json!({ "autorouter": { "ignore_net_classes": classes } }),
        ))
    };
    let run = |version: Option<&'static str>, settings: RouteSettings| async move {
        let temp = tempfile::tempdir().unwrap();
        let (mut client, calls) = rules_server(temp.path(), false, false);
        client.server_version = version.map(str::to_string);
        let dsn = temp.path().join("board.dsn");
        std::fs::write(&dsn, "(pcb board)").unwrap();
        let result = timeout(
            Duration::from_secs(20),
            super::run_state_machine(
                &mut client,
                &dsn,
                &temp.path().join("board.ses.tmp"),
                &settings,
                &Map::new(),
                None,
                Instant::now(),
                &mut HeldBoard::default(),
            ),
        )
        .await
        .expect("the scripted run ends");
        client.close().await;
        (result, calls_made(&calls))
    };

    let (result, calls) = run(
        Some("2.5.0"),
        ignoring(&["mine", "copperpour_unrouted_0001"]),
    )
    .await;
    assert_eq!(calls, ["tools/list "]);
    let refusal = super::super::routing_failed(result.expect_err("refused"))
        .expect("a refusal, not a handler error");
    assert_eq!(
        crate::mcp::error::extract_error_kind(&refusal).as_deref(),
        Some("plan_blocked")
    );
    let crate::mcp::protocol::ToolContent::Text { text } = &refusal.content[0] else {
        panic!("structured error must be text JSON");
    };
    let body: Value = serde_json::from_str(text).unwrap();
    let reason = body["error"]["reasons"][0].as_str().unwrap();
    assert!(
        reason.starts_with("Freerouting 2.5.0 still routes ignored net classes"),
        "{body}"
    );
    assert!(reason.contains("(copperpour_unrouted_0001)"), "{body}");

    for (version, classes) in [
        (Some("2.6.0"), &["copperpour_unrouted_0001"][..]),
        (None, &["copperpour_unrouted_0001"][..]),
        (Some("dev"), &["copperpour_unrouted_0001"][..]),
        (Some("2.5.0"), &["mine"][..]),
    ] {
        let (result, calls) = run(version, ignoring(classes)).await;
        if let Err(error) = &result {
            assert!(
                InputRefused::in_error(error).is_none(),
                "{version:?} {classes:?}: {error:#}"
            );
        }
        assert!(
            calls.iter().any(|call| call == "create_session "),
            "{version:?} {classes:?}: {calls:?}"
        );
    }
}

/// Without `upload_job_kicad_file`, a rules file whose every rule binds
/// only pads is not sent, as before, and the answer says so.
#[cfg(unix)]
#[tokio::test]
async fn a_jar_without_kicad_files_routes_pad_only_rules_unsent() {
    let temp = tempfile::tempdir().unwrap();
    let rules = custom_rules_in(
        temp.path(),
        "(version 1)\n(rule \"silk\" (condition \"A.Type == 'Pad'\") \
             (constraint silk_clearance (min 0.15mm)))\n",
    );
    assert!(rules.breakable.is_none(), "{rules:?}");
    let (mut client, calls) = rules_server(temp.path(), false, false);
    let evidence = route_with_rules(temp.path(), &mut client, &rules)
        .await
        .expect("the job routes");
    client.close().await;
    assert_eq!(evidence.final_state, "COMPLETED");
    assert_eq!(
        evidence.project_rules_not_applied,
        [format!(
            "{}: not sent, this Freerouting has no upload_job_kicad_file; its rules bind \
                 only pads, which routing cannot break",
            rules.path.display()
        )]
    );
    let calls = calls_made(&calls);
    assert!(
        !calls.iter().any(|call| call.ends_with(".kicad_dru")),
        "{calls:?}"
    );
}

/// A rules file Freerouting cannot read ends the call with its answer,
/// before the job starts.
#[cfg(unix)]
#[tokio::test]
async fn a_rules_file_freerouting_refuses_ends_the_call_before_the_job_starts() {
    let temp = tempfile::tempdir().unwrap();
    let rules = custom_rules_in(temp.path(), BREAKABLE_RULES);
    let (mut client, calls) = rules_server(temp.path(), true, true);
    let error = route_with_rules(temp.path(), &mut client, &rules)
        .await
        .expect_err("Freerouting refused the file");
    client.close().await;
    let message = format!("{error:#}");
    assert!(
        message.contains("Couldn't read the KiCad file 'board.kicad_dru': no rules"),
        "{message}"
    );
    let calls = calls_made(&calls);
    assert!(
        !calls.iter().any(|call| call.starts_with("start_job")),
        "{calls:?}"
    );
}

/// Calls `route_specctra_dsn` with `args` (`jar_path`, `dsn_path` and
/// `ses_output_path` in `temp` added) behind [`with_fake_java`], against
/// a server that takes `update_job_settings` but cannot read settings
/// back. Returns the tool's answer and the settings body it sent.
#[cfg(unix)]
fn route_through_the_tool(temp: &Path, args: Value) -> (Value, Value) {
    let sent = temp.join("sent.json");
    let mut tools = conforming_tools_list();
    let by_path = tools["tools"][3]["inputSchema"].clone();
    tools["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "update_job_settings", "inputSchema": by_path }));
    let server = format!(
        r#"while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"initialize"'*) result='{{"protocolVersion":"2025-06-18"}}' ;;
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *update_job_settings*) printf '%s' "$line" > '{sent}'; result='{{}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *get_job_details*) result='{{"state":"COMPLETED"}}' ;;
    *download_job_output_to_local_file*)
      file=$(printf '%s' "$line" | sed -n 's/.*"filePath":"\([^"]*\)".*/\1/p')
      printf '(session board)' > "$file"; result='{{}}' ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$result"
done"#,
        sent = sent.display(),
    );
    let answer = tool_answer(temp, &server, args);
    let request: Value = serde_json::from_str(
        &std::fs::read_to_string(&sent).expect("update_job_settings was called"),
    )
    .unwrap();
    (answer, request["params"]["arguments"]["body"].clone())
}

/// `route_specctra_dsn`'s answer to `args` (`jar_path`, `dsn_path` and
/// `ses_output_path` in `temp` added) behind [`with_fake_java`], whose
/// `java` runs `server`.
#[cfg(unix)]
fn tool_answer(temp: &Path, server: &str, mut args: Value) -> Value {
    let jar = temp.join("freerouting.jar");
    let dsn = temp.join("board.dsn");
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let paths = args.as_object_mut().unwrap();
    paths.insert("jar_path".into(), json!(jar.display().to_string()));
    paths.insert("dsn_path".into(), json!(dsn.display().to_string()));
    paths.insert(
        "ses_output_path".into(),
        json!(temp.join("board.ses").display().to_string()),
    );
    let context = crate::tools::ToolContext::new(
        crate::tools::ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: false,
        },
        std::sync::Arc::new(crate::router::ToolRouter::empty()),
    );
    let result = with_fake_java(
        temp,
        server,
        super::super::route_specctra_dsn(&args, &context),
    )
    .expect("the tool answers");
    let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
        panic!("the answer is text JSON");
    };
    serde_json::from_str(text).unwrap()
}

/// Through the tool, the project's rules file reaches the run, refused
/// as `plan_blocked` when it cannot be routed with: a file that does not
/// parse before Freerouting starts, and a file with a rule a route can
/// break, by a JAR without `upload_job_kicad_file`, before any tool is
/// called.
#[cfg(unix)]
#[test]
fn route_specctra_dsn_refuses_a_rules_file_it_cannot_route_with() {
    for (rules, reason, started) in [
        (
            "(version 1)\n(rule unterminated",
            "the custom rules file {} does not parse",
            false,
        ),
        (
            BREAKABLE_RULES,
            "this Freerouting cannot take the custom rules file {}",
            true,
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let answer = refusal_through_the_tool(temp.path(), rules);
        let path = temp.path().join("board.kicad_dru");
        assert_eq!(answer["error"]["kind"], "plan_blocked", "{answer}");
        assert_eq!(
            answer["error"]["operation"], "route_specctra_dsn",
            "{answer}"
        );
        assert!(
            answer["error"]["reasons"][0]
                .as_str()
                .unwrap()
                .starts_with(&reason.replace("{}", &path.display().to_string())),
            "{answer}"
        );
        assert!(
            answer["message"]
                .as_str()
                .unwrap()
                .ends_with("Nothing was routed."),
            "{answer}"
        );
        // The server logs its start and every tool call.
        let calls = std::fs::read_to_string(temp.path().join("calls.log")).unwrap_or_default();
        assert_eq!(calls, if started { "started\n" } else { "" }, "{answer}");
        assert!(!temp.path().join("board.ses").exists());
    }
}

/// `route_specctra_dsn`'s answer for `board.dsn` in `temp`, beside a
/// `board.kicad_pro` with `board.kicad_dru` holding `rules`, against a
/// server without `upload_job_kicad_file` that logs its start and every
/// tool call to `calls.log`.
#[cfg(unix)]
fn refusal_through_the_tool(temp: &Path, rules: &str) -> Value {
    std::fs::write(temp.join("board.kicad_pro"), "{}").unwrap();
    std::fs::write(temp.join("board.kicad_dru"), rules).unwrap();
    let calls = temp.join("calls.log");
    let server = format!(
        r#"printf 'started\n' >> '{calls}'
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"initialize"'*) result='{{"protocolVersion":"2025-06-18"}}' ;;
    *'"tools/list"'*) result='{tools}' ;;
    *)
      printf '%s\n' "$line" >> '{calls}'
      case "$line" in
        *create_session*) result='{{"sessionId":"s1"}}' ;;
        *enqueue_job*) result='{{"jobId":"job123"}}' ;;
        *get_job_details*) result='{{"state":"COMPLETED"}}' ;;
        *download_job_output_to_local_file*)
          file=$(printf '%s' "$line" | sed -n 's/.*"filePath":"\([^"]*\)".*/\1/p')
          printf '(session board)' > "$file"; result='{{}}' ;;
        *) result='{{}}' ;;
      esac ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$result"
done"#,
        tools = conforming_tools_list(),
        calls = calls.display(),
    );
    tool_answer(temp, &server, json!({}))
}

/// The tool reads the project next to the DSN and sends its rules to
/// Freerouting, under the caller's own settings, which win.
#[cfg(unix)]
#[test]
fn route_specctra_dsn_sends_the_project_rules_to_freerouting() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("board.kicad_pro"),
        json!({ "board": { "design_settings": { "rules": {
            "min_copper_edge_clearance": 0.5,
            "min_hole_clearance": 0.25
        } } } })
        .to_string(),
    )
    .unwrap();

    let (answer, sent) = route_through_the_tool(
        temp.path(),
        json!({ "router_settings": { "hole_clearance_um": 200 } }),
    );

    assert_eq!(
        sent,
        json!({ "copper_to_edge_clearance_um": 500.0, "hole_clearance_um": 200 }),
        "{answer}"
    );
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(
        answer["project_rules"]["sent"],
        json!({ "copper_to_edge_clearance_um": 500.0, "hole_clearance_um": 250.0 }),
        "{answer}"
    );
}

/// With `neck_to_min_track_width`, the tool sends the project's
/// `min_track_width` as `neck_width_um`, among the caller's settings, and
/// reports it.
#[cfg(unix)]
#[test]
fn route_specctra_dsn_sends_the_min_track_width_as_neck_width_when_asked() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("board.kicad_pro"),
        json!({ "board": { "design_settings": { "rules": {
            "min_track_width": 0.15
        } } } })
        .to_string(),
    )
    .unwrap();

    let (answer, sent) =
        route_through_the_tool(temp.path(), json!({ "neck_to_min_track_width": true }));

    assert_eq!(sent, json!({ "neck_width_um": 150.0 }), "{answer}");
    assert_eq!(answer["success"], true, "{answer}");
    assert_eq!(answer["project_rules"]["neck_width_um"], 150.0, "{answer}");
}

/// Freerouting writes its log under each platform's own log directory
/// (its `AppPaths.resolveLogDirectory`), so the unrouted count is read
/// from there, not from the Linux path on macOS and Windows (#1501).
#[test]
fn the_log_is_looked_for_where_freerouting_writes_it_on_each_platform() {
    let home = Some(PathBuf::from("/home/u"));
    let set = |pairs: &'static [(&'static str, &'static str)]| {
        move |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| std::ffi::OsString::from(value))
        }
    };
    let both = set(&[("LOCALAPPDATA", "/local"), ("XDG_STATE_HOME", "/state")]);
    let none = set(&[]);
    let blank = set(&[("LOCALAPPDATA", " "), ("XDG_STATE_HOME", "")]);
    assert_eq!(
        freerouting_log_dir("macos", home.clone(), both),
        Some(PathBuf::from("/home/u/Library/Logs/freerouting"))
    );
    assert_eq!(
        freerouting_log_dir("windows", home.clone(), both),
        Some(PathBuf::from("/local/freerouting/logs"))
    );
    assert_eq!(
        freerouting_log_dir("windows", home.clone(), none),
        Some(PathBuf::from("/home/u/AppData/Local/freerouting/logs"))
    );
    assert_eq!(
        freerouting_log_dir("linux", home.clone(), both),
        Some(PathBuf::from("/state/freerouting/logs"))
    );
    assert_eq!(
        freerouting_log_dir("linux", home.clone(), none),
        Some(PathBuf::from("/home/u/.local/state/freerouting/logs"))
    );
    assert_eq!(
        freerouting_log_dir("windows", home.clone(), blank),
        Some(PathBuf::from("/home/u/AppData/Local/freerouting/logs"))
    );
    assert_eq!(
        freerouting_log_dir("linux", home.clone(), blank),
        Some(PathBuf::from("/home/u/.local/state/freerouting/logs"))
    );
    assert_eq!(freerouting_log_dir("macos", None, both), None);
    assert_eq!(freerouting_log_dir("linux", None, none), None);
}

/// `COPPERPOUR_HOME` moves Copperpour's own files, not Freerouting's: the
/// log is still looked for under the account's home, where Freerouting
/// writes it. Run in a child process, since the variables are
/// process-wide.
#[test]
fn copperpour_home_does_not_move_where_the_log_is_looked_for() {
    const CHILD: &str = "COPPERPOUR_TEST_FREEROUTING_LOG_HOME_CHILD";
    let name = "copperpour_home_does_not_move_where_the_log_is_looked_for";
    let overridden = std::env::temp_dir().join("copperpour-home-override");
    if std::env::var_os(CHILD).is_none() {
        let module = module_path!().split_once("::").expect("crate::module").1;
        let test = format!("{module}::{name}");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test.as_str(), "--nocapture"])
            .env(CHILD, "1")
            .env(crate::app_dirs::HOME_OVERRIDE, &overridden)
            .env_remove("FREEROUTING_LOG")
            .env_remove("XDG_STATE_HOME")
            .env_remove("LOCALAPPDATA")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let account = crate::app_dirs::account_home_dir().expect("the account has a home directory");
    let log = freerouting_log_path().expect("a log path");
    assert!(
        log.starts_with(&account),
        "{log:?} is not under {account:?}"
    );
    assert!(
        !log.starts_with(&overridden),
        "{log:?} follows COPPERPOUR_HOME"
    );
}

/// The count `route_response` decides on comes from the job's own lines
/// in Freerouting's log, read when the job ends. Run in a child process,
/// since `FREEROUTING_LOG` is process-wide.
#[cfg(unix)]
#[tokio::test]
async fn a_completed_job_reports_the_unrouted_count_from_its_log() {
    const CHILD: &str = "COPPERPOUR_TEST_FREEROUTING_LOG_UNROUTED_CHILD";
    let temp = tempfile::tempdir().unwrap();
    let log = match std::env::var_os(CHILD) {
        None => {
            let log = temp.path().join("freerouting.log");
            // A job id no other test uses: only this child sets FREEROUTING_LOG,
            // and other jobs' tags find no line of theirs here.
            std::fs::write(
                &log,
                "\
2026-10-29 17:52:37.907 INFO   [BEEF01] Auto-routing pass #29 on board 'a' was completed in 17.53 seconds with score 944.89 (5 unrouted and 0 violations), using 1.00 CPU seconds.
2026-10-29 17:52:39.000 INFO   [BEEF01] Auto-routing pass #30 on board 'a' was completed in 17.53 seconds with score 950.12 (3 unrouted and 0 violations), using 1.00 CPU seconds.
",
            )
            .unwrap();
            let module = module_path!().split_once("::").expect("crate::module").1;
            let test = format!("{module}::a_completed_job_reports_the_unrouted_count_from_its_log");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test.as_str(), "--nocapture"])
                .env(CHILD, "1")
                .env("FREEROUTING_LOG", &log)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        Some(_) => {
            PathBuf::from(std::env::var_os("FREEROUTING_LOG").expect("parent sets FREEROUTING_LOG"))
        }
    };
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let script = temp.path().join("server.sh");
    std::fs::write(
        &script,
        format!(
            r#"n=0
while read -r line; do
  n=$((n+1))
  case "$line" in
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"beef01aa"}}' ;;
    *get_job_details*) result='{{"state":"COMPLETED"}}' ;;
    *download_job_output_to_local_file*) printf '(session board)' > '{output}'; result='{{}}'; last=1 ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$n" "$result"
  if [ -n "${{last:-}}" ]; then exit 0; fi
done
"#,
            tools = conforming_tools_list(),
            output = temporary.display(),
        ),
    )
    .unwrap();
    let mut client = scripted_client(&format!("exec sh '{}'", script.display()));
    let settings = RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: None,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: None,
        poll_interval: Duration::from_millis(10),
        overall_timeout: Duration::from_secs(30),
    };

    let evidence = timeout(
        Duration::from_secs(20),
        run_state_machine(&mut client, &dsn, &temporary, &settings, Instant::now()),
    )
    .await
    .expect("the scripted job ends")
    .expect("the routed board is kept");
    client.close().await;

    assert_eq!(evidence.final_state, "COMPLETED");
    assert_eq!(evidence.unrouted, Some(3), "the last count of the job");
    assert_eq!(
        evidence.freerouting_log.as_deref(),
        Some(log.to_str().unwrap()),
        "the log the count was read from"
    );
}

#[test]
fn routing_activity_is_read_from_the_jobs_own_log_lines() {
    // Lines as Freerouting 2.5.0 writes them; [B00000] is another job.
    let log = "\
2026-10-29 17:52:37.907 INFO   [A3AA32] Auto-routing pass #7 on board '7c06' was completed in 17.53 seconds with score 944.89 (9 unrouted and 218 violations), using 194.58 CPU seconds and the job allocated 188.63 GB of memory so far.
2026-10-29 17:52:38.001 DEBUG  [A3AA32]   Net 'SCK2' has 4 incomplete(s)
2026-10-29 17:52:39.000 INFO   [B00000] Auto-routing pass #2 on board 'ffff' was completed in 1.00 seconds with score 1.00 (50 unrouted and 3 violations), using 1.00 CPU seconds.
";
    assert_eq!(
        latest_activity(log, "[A3AA32]").as_deref(),
        Some("pass 7: 9 unrouted, 218 violations")
    );
    let optimizing = format!(
        "{log}2026-10-29 17:54:26.961 INFO   [A3AA32] Optimization stage started on board 'ce32'. Baseline router score: 980.71, optimizer score: 71.70, incomplete connections: 0, clearance violations: 218.\n"
    );
    assert_eq!(
        latest_activity(&optimizing, "[A3AA32]").as_deref(),
        Some("optimizing, 0 unrouted, 218 violations")
    );
    let optimizer_pass = format!(
        "{optimizing}2026-10-29 17:58:00.204 INFO   [A3AA32] Optimizer pass #2 on board '008e' was completed in 152.08 seconds with the score of 84.26 (0 unrouted and 218 violations).
2026-10-29 17:58:00.204 INFO   [A3AA32] Optimizer pass #2: optimizer score 73.70 -> 84.26 (IMPROVED, 14.3278%), router score: 980.71, incomplete connections: 0, clearance violations: 218.\n"
    );
    assert_eq!(
        latest_activity(&optimizer_pass, "[A3AA32]").as_deref(),
        Some("optimizer pass 2: score 73.70 -> 84.26 (improved)")
    );
    assert_eq!(latest_activity(log, "[C11111]"), None);
}

/// `get_job_details` says `ROUTING` for the fanout and the routing passes
/// alike, and a pass of either is logged only when it ends: the log's
/// lines at the start of each tell them apart.
#[test]
fn the_fanout_and_the_routing_are_told_apart() {
    // The job's lines in order, as Freerouting 2.6.0 writes them, each
    // with the activity once it is the last one.
    let mut log = String::new();
    for (line, activity) in [
        (
            "Fanout stage started on board '9f0c' with 2307 of 2969 SMD pins needing fanout (597 already connected, 65 netless, 0 ignored).",
            "fanout started, 2307 to fan out",
        ),
        // The escape of one BGA, not a fanout pass.
        (
            "Fanout pass #0 on board 'e933' completed in 0.00 seconds with 0 SMD pins fanouted, 0 not routed, 9 insert errors, +0 extra vias (0 SMD pins still to check in pass, ripup costs=0).",
            "fanout started, 2307 to fan out",
        ),
        (
            "Fanout pass #1 on board '001c' completed in 4520.19 seconds with 354 SMD pins fanouted, 8 not routed, 0 insert errors, +7 extra vias (0 SMD pins still to check in pass, ripup costs=100).",
            "fanout pass 1: 354 fanned out, 8 not routed",
        ),
        (
            "Auto-routing stage started on board '001c' with baseline score 687.37 for 521 unrouted items.",
            "routing started",
        ),
        // One violation is in the singular.
        (
            "Auto-routing pass #1 on board '7c06' was completed in 17.53 seconds with score 944.89 (9 unrouted and 1 violation), using 194.58 CPU seconds and the job allocated 188.63 GB of memory so far.",
            "pass 1: 9 unrouted, 1 violation",
        ),
    ] {
        log.push_str(&format!("INFO   [A3AA32] {line}\n"));
        assert_eq!(
            latest_activity(&log, "[A3AA32]").as_deref(),
            Some(activity),
            "{line}"
        );
    }
}

/// A server scripted in sh whose `get_job_details` answers follow
/// `polls`, one word per poll: `miss` leaves the poll unanswered, `late`
/// answers it after the client has given up on it, `error` answers it
/// with a JSON-RPC error, any other word is the job state returned; polls
/// past the last word are a `miss`. Only `miss` and `late` polls are given
/// up early. Each poll it receives is appended to `poll_log`.
#[cfg(unix)]
fn polled_server(temp: &Path, polls: &[&str], temporary: &Path, poll_log: &Path) -> LocalMcpClient {
    let script = temp.join("server.sh");
    std::fs::write(
        &script,
        format!(
            r#"n=0; set -- {polls}
while read -r line; do
  n=$((n+1))
  case "$line" in
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *get_job_details*)
      echo poll >> '{poll_log}'
      answer=${{1:-miss}}; [ $# -gt 0 ] && shift
      case "$answer" in
        miss) continue ;;
        late) sleep 0.3; result='{{"state":"RUNNING"}}' ;;
        error) printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32000,"message":"boom"}}}}\n' "$n"; continue ;;
        *) result="{{\"state\":\"$answer\"}}" ;;
      esac ;;
    *download_job_output_to_local_file*)
      printf '(session board)' > '{output}'; result='{{}}'
      if [ "$answer" = COMPLETED ]; then last=1; fi ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$n" "$result"
  if [ -n "${{last:-}}" ]; then exit 0; fi
done
"#,
            polls = polls.join(" "),
            tools = conforming_tools_list(),
            output = temporary.display(),
            poll_log = poll_log.display(),
        ),
    )
    .unwrap();
    let mut client = scripted_client(&format!("exec sh '{}'", script.display()));
    let mut unanswered = polls
        .iter()
        .map(|poll| matches!(*poll, "miss" | "late"))
        .collect::<Vec<_>>()
        .into_iter();
    client.gives_up_on = Some(Box::new(move |tool| {
        tool == "get_job_details" && unanswered.next().unwrap_or(true)
    }));
    client
}

#[cfg(unix)]
fn quick_poll_settings() -> RouteSettings {
    RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: None,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: None,
        poll_interval: Duration::from_millis(10),
        overall_timeout: Duration::from_secs(30),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn unanswered_polls_are_survived_and_late_answers_skipped() {
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    let poll_log = temp.path().join("polls.log");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    // Ten polls in a row unanswered, the first of them answered too late;
    // then one answer, which starts the count again: one more miss is
    // survived before the job completes.
    let mut polls = vec!["late"];
    polls.extend(["miss"; 9]);
    polls.extend(["RUNNING", "miss", "COMPLETED"]);
    let mut client = polled_server(temp.path(), &polls, &temporary, &poll_log);

    let evidence = timeout(
        Duration::from_secs(20),
        run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &quick_poll_settings(),
            Instant::now(),
        ),
    )
    .await
    .expect("the scripted job ends")
    .expect("unanswered polls do not end the job");
    client.close().await;

    assert_eq!(evidence.final_state, "COMPLETED");
    assert_eq!(evidence.poll_count, 2, "only answered polls are counted");
    assert_eq!(
        std::fs::read_to_string(&poll_log).unwrap().lines().count(),
        13
    );
}

#[cfg(unix)]
#[tokio::test]
async fn the_job_is_given_up_after_ten_unanswered_polls_in_a_row() {
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    let poll_log = temp.path().join("polls.log");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let mut client = polled_server(temp.path(), &[], &temporary, &poll_log);

    let error = timeout(
        Duration::from_secs(20),
        run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &quick_poll_settings(),
            Instant::now(),
        ),
    )
    .await
    .expect("the job is given up")
    .expect_err("a server that never answers fails the job");
    client.close().await;

    assert!(is_request_timeout(&error), "unexpected error: {error:#}");
    assert_eq!(
        std::fs::read_to_string(&poll_log).unwrap().lines().count(),
        MAX_MISSED_POLLS as usize + 1,
        "the poll after the last one allowed to go unanswered fails the job"
    );
}

/// Only a timed-out poll is retried: any other error on a poll fails the
/// job at once, with its own message.
#[cfg(unix)]
#[tokio::test]
async fn a_poll_answered_with_an_error_fails_the_job_at_once() {
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    let temporary = temp.path().join("board.ses.tmp");
    let poll_log = temp.path().join("polls.log");
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let mut client = polled_server(temp.path(), &["error", "COMPLETED"], &temporary, &poll_log);

    let error = timeout(
        Duration::from_secs(20),
        run_state_machine(
            &mut client,
            &dsn,
            &temporary,
            &quick_poll_settings(),
            Instant::now(),
        ),
    )
    .await
    .expect("the job is given up")
    .expect_err("an error on a poll fails the job");
    client.close().await;

    assert!(!is_request_timeout(&error), "unexpected error: {error:#}");
    assert!(format!("{error:#}").contains("boom"), "{error:#}");
    assert_eq!(
        std::fs::read_to_string(&poll_log).unwrap().lines().count(),
        1,
        "the error is not retried"
    );
}

#[test]
fn a_timed_out_poll_is_told_apart_from_other_errors() {
    let timed_out = anyhow::Error::from(RequestTimedOut {
        method: "tools/call".into(),
    })
    .context("call Freerouting MCP tool 'get_job_details'");
    assert!(is_request_timeout(&timed_out));
    assert_eq!(
        format!("{timed_out:#}"),
        "call Freerouting MCP tool 'get_job_details': \
             Freerouting MCP request 'tools/call' timed out"
    );
    assert!(!is_request_timeout(&anyhow::anyhow!(
        "Freerouting MCP closed stdout before responding"
    )));
}

#[test]
fn only_answers_to_earlier_requests_are_stale() {
    assert!(is_stale_response(&json!({ "id": 4, "result": {} }), 5));
    assert!(!is_stale_response(&json!({ "id": 5, "result": {} }), 5));
    assert!(!is_stale_response(&json!({ "id": 6, "result": {} }), 5));
    assert!(!is_stale_response(&json!({ "id": "4", "result": {} }), 5));
}

#[test]
fn a_missed_poll_is_always_reported_and_so_is_the_next_answer() {
    let mut progress = JobProgress::new("a3aa32eb");
    progress.log = None;
    let details = json!({ "current_pass": 3 });
    let started = Instant::now();
    let at = |seconds| started + Duration::from_secs(seconds);

    assert!(
        progress
            .next_message("RUNNING", &details, started, at(5))
            .is_some()
    );
    assert_eq!(
        progress.missed_poll_message(1, started, at(35)),
        "Freerouting not answering, 1/10 polls missed in a row (0m35s)"
    );
    assert_eq!(
        progress.missed_poll_message(2, started, at(65)),
        "Freerouting not answering, 2/10 polls missed in a row (1m05s)"
    );
    // The job answers again, unchanged and inside the heartbeat: the
    // caller still learns that it is back.
    assert_eq!(
        progress
            .next_message("RUNNING", &details, started, at(66))
            .as_deref(),
        Some("Freerouting running, pass 3 (1m06s)")
    );
    assert_eq!(progress.sent, 4);
}

#[test]
fn an_unchanged_job_is_reported_once_then_at_each_heartbeat() {
    let mut progress = JobProgress::new("a3aa32eb");
    progress.log = None;
    let details = json!({ "current_pass": 3 });
    let started = Instant::now();
    let at = |seconds| started + Duration::from_secs(seconds);

    assert_eq!(
        progress
            .next_message("RUNNING", &details, started, at(5))
            .as_deref(),
        Some("Freerouting running, pass 3 (0m05s)")
    );
    // Same state, inside the heartbeat: nothing new to say.
    assert_eq!(
        progress.next_message("RUNNING", &details, started, at(10)),
        None
    );
    assert_eq!(
        progress.next_message("RUNNING", &details, started, at(64)),
        None
    );
    // Still the same, but a minute after the last report: the heartbeat.
    assert_eq!(
        progress
            .next_message("RUNNING", &details, started, at(65))
            .as_deref(),
        Some("Freerouting running, pass 3 (1m05s)")
    );
    // A change is reported at once, and progress keeps increasing.
    assert_eq!(
        progress
            .next_message("RUNNING", &json!({ "current_pass": 4 }), started, at(66))
            .as_deref(),
        Some("Freerouting running, pass 4 (1m06s)")
    );
    assert_eq!(progress.sent, 3);
}

#[test]
fn the_log_activity_replaces_the_pass_number() {
    let mut progress = JobProgress::new("a3aa32eb");
    progress.log = None;
    let details = json!({ "stage": "ROUTING", "current_pass": 3 });
    let started = Instant::now();
    assert_eq!(
        progress
            .next_message("RUNNING", &details, started, started)
            .as_deref(),
        Some("Freerouting running, stage routing, pass 3 (0m00s)")
    );
    progress.activity = Some("pass 7: 9 unrouted, 218 violations".to_string());
    assert_eq!(
        progress
            .next_message("RUNNING", &details, started, started)
            .as_deref(),
        Some("Freerouting running, pass 7: 9 unrouted, 218 violations (0m00s)")
    );
}

#[test]
fn every_terminal_job_state_ends_the_poll_loop() {
    for (state, expected) in [
        ("COMPLETED", JobState::Completed),
        ("completed", JobState::Completed),
        ("FAILED", JobState::Ended),
        ("CANCELLED", JobState::Ended),
        ("CANCELED", JobState::Ended),
        ("TIMED_OUT", JobState::EndedWithoutOutput),
        ("TERMINATED", JobState::EndedWithoutOutput),
        ("INVALID", JobState::EndedWithoutOutput),
        ("timed_out", JobState::EndedWithoutOutput),
        ("QUEUED", JobState::Running),
        ("RUNNING", JobState::Running),
        ("SOMETHING_NEW", JobState::Running),
    ] {
        assert_eq!(JobState::of(state), expected, "{state}");
    }
}

#[test]
fn the_optimizer_bound_counts_from_the_first_poll_that_sees_the_optimizer() {
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);

    let mut bound = OptimizerBound::new(Some(60));
    // Still routing: however long it takes, the bound does not run.
    assert!(!bound.reached(false, at(0)));
    assert!(!bound.reached(false, at(600)));
    // The optimizer is seen at 610 s: a minute from there.
    assert!(!bound.reached(true, at(610)));
    assert!(!bound.reached(true, at(669)));
    // A poll that no longer sees it does not restart the clock.
    assert!(!bound.reached(false, at(660)));
    assert!(bound.reached(false, at(670)));

    let mut zero = OptimizerBound::new(Some(0));
    assert!(!zero.reached(false, at(0)));
    assert!(
        zero.reached(true, at(1)),
        "0 stops at the first optimizer poll"
    );

    let mut none = OptimizerBound::new(None);
    assert!(!none.reached(true, at(0)));
    assert!(!none.reached(true, at(86_400)));
}

#[test]
fn optimize_seconds_above_a_day_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&jar, "").unwrap();
    std::fs::write(&dsn, "").unwrap();
    let settings = |optimize_seconds| RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: None,
        poll_interval: Duration::from_secs(3),
        overall_timeout: Duration::from_secs(default_overall_timeout_seconds(optimize_seconds)),
    };
    // 86400 leaves no room for routing within the longest overall
    // timeout: 86399 is the largest window accepted, by default or with
    // the longest explicit overall timeout.
    assert_eq!(MAX_OPTIMIZE_SECONDS, 86_399);
    for accepted in [None, Some(0), Some(86_399)] {
        validate_inputs(&jar, &dsn, &ses, &settings(accepted)).unwrap();
    }
    let longest = RouteSettings {
        overall_timeout: Duration::from_secs(MAX_OVERALL_TIMEOUT_SECONDS),
        ..settings(Some(86_399))
    };
    validate_inputs(&jar, &dsn, &ses, &longest).unwrap();
    for refused in [86_400, 86_401] {
        let error = validate_inputs(&jar, &dsn, &ses, &settings(Some(refused)))
            .unwrap_err()
            .to_string();
        assert_eq!(error, "optimize_seconds must be between 0 and 86399");
    }
}

#[test]
fn the_default_overall_timeout_adds_the_optimizer_window_up_to_a_day() {
    assert_eq!(default_overall_timeout_seconds(None), 900);
    assert_eq!(default_overall_timeout_seconds(Some(0)), 900);
    assert_eq!(default_overall_timeout_seconds(Some(1100)), 2000);
    assert_eq!(default_overall_timeout_seconds(Some(86_000)), 86_400);
    assert_eq!(default_overall_timeout_seconds(Some(u64::MAX)), 86_400);
}

#[test]
fn an_overall_timeout_within_the_optimizer_window_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&jar, "").unwrap();
    std::fs::write(&dsn, "").unwrap();
    let settings = |optimize_seconds, overall| RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: None,
        poll_interval: Duration::from_secs(3),
        overall_timeout: Duration::from_secs(overall),
    };
    // The 900 s default with optimize_seconds 1100 killed a run whose
    // optimizer was still within its window.
    for (optimize, overall) in [(1100, 900), (1100, 1100)] {
        let error = validate_inputs(&jar, &dsn, &ses, &settings(Some(optimize), overall))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!(
                "overall_timeout_seconds ({overall}) must exceed optimize_seconds ({optimize})"
            )),
            "{error}"
        );
    }
    // The optimizer off does not lift the refusal: the two values still
    // contradict each other.
    let off = RouteSettings {
        optimizer_enabled: Some(false),
        ..settings(Some(1100), 1100)
    };
    assert!(validate_inputs(&jar, &dsn, &ses, &off).is_err());
    validate_inputs(&jar, &dsn, &ses, &settings(Some(1100), 1101)).unwrap();
    validate_inputs(&jar, &dsn, &ses, &settings(None, 900)).unwrap();
}

#[test]
fn optimizer_stage_is_seen_in_the_log() {
    let mut progress = JobProgress::new("a3aa32eb");
    assert!(!progress.is_optimizing());
    progress.activity = Some("pass 18: 0 unrouted, 218 violations".into());
    assert!(!progress.is_optimizing());
    progress.activity = Some("optimizing, 218 violations".into());
    assert!(progress.is_optimizing());
    progress.activity = Some("optimizer pass 2: score 73.70 -> 84.26 (improved)".into());
    assert!(progress.is_optimizing());
}

/// Appends `text` to the log at `path`, as Freerouting does.
fn append_to_log(path: &Path, text: &str) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

#[test]
fn the_log_is_read_incrementally_through_a_flood_of_debug_lines() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("freerouting.log");
    let mut progress = JobProgress::new("933480eb");
    progress.log = Some(path.clone());

    append_to_log(
        &path,
        "2026-10-30 00:41:02.000 INFO   [933480] Auto-routing pass #8 on board 'a' was completed in 16.00 seconds with score 964.79 (4 unrouted and 218 violations), using 1.00 CPU seconds.\n",
    );
    progress.read_log();
    assert_eq!(progress.unrouted, Some(4));

    // The optimizer completes the board, then one of its passes writes
    // 1.3 MB of DEBUG lines before the next poll: more than any fixed tail.
    append_to_log(
        &path,
        "2026-10-30 00:56:24.082 INFO   [933480] Optimizer pass #3: optimizer score 119.14 -> 116.76 (REGRESSED, -1.9974%), router score: 979.51, incomplete connections: 0, clearance violations: 220.\n",
    );
    let debug = "2026-10-30 00:58:00.000 DEBUG  [933480]   Net 'SCK2' has 4 incomplete(s)\n";
    append_to_log(
        &path,
        &debug.repeat(LOG_TAIL_BYTES as usize / debug.len() * 5),
    );
    progress.read_log();
    assert_eq!(progress.unrouted, Some(0));
    assert_eq!(
        progress.activity.as_deref(),
        Some("optimizer pass 3: score 119.14 -> 116.76 (regressed)")
    );

    // A read that finds neither keeps what the previous ones found.
    append_to_log(&path, debug);
    progress.read_log();
    assert_eq!(progress.unrouted, Some(0));
    assert_eq!(
        progress.activity.as_deref(),
        Some("optimizer pass 3: score 119.14 -> 116.76 (regressed)")
    );
}

#[test]
fn a_line_cut_by_a_read_is_taken_once_complete() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("freerouting.log");
    let mut progress = JobProgress::new("933480eb");
    progress.log = Some(path.clone());

    append_to_log(
        &path,
        "2026-10-30 00:56:24.082 INFO   [933480] Optimizer pass #3: optimizer score 119.14 -> 116.76 (REGRESSED, -1.9974%), router score: 979.51, incomplete connections: 0, clearance violations: 220.\n",
    );
    append_to_log(
        &path,
        "2026-10-30 01:01:05.787 INFO   [933480] Optimizer pass #4: optimizer score 119.14 -> 119.14 (UNCHANGED, 0.0000%), router score: 979.51, incomplete ",
    );
    progress.read_log();
    assert_eq!(
        progress.activity.as_deref(),
        Some("optimizer pass 3: score 119.14 -> 116.76 (regressed)")
    );
    append_to_log(&path, "connections: 0, clearance violations: 220.\n");
    assert_eq!(progress.read_unrouted(), Some(0));
    assert_eq!(
        progress.activity.as_deref(),
        Some("optimizer pass 4: score 119.14 -> 119.14 (unchanged)")
    );
}

#[test]
fn a_log_replaced_by_a_shorter_one_is_read_again_from_its_tail() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("freerouting.log");
    let mut progress = JobProgress::new("933480eb");
    progress.log = Some(path.clone());

    let debug = "2026-10-30 00:40:00.000 DEBUG  [933480]   Net 'SCK2' has 4 incomplete(s)\n";
    append_to_log(&path, &debug.repeat(100));
    append_to_log(
        &path,
        "2026-10-30 00:41:02.000 INFO   [933480] Auto-routing pass #8 on board 'a' was completed in 16.00 seconds with score 964.79 (4 unrouted and 218 violations), using 1.00 CPU seconds.\n",
    );
    // Ends inside a line: what is kept of it belongs to this file only.
    append_to_log(
        &path,
        "2026-10-30 00:41:20.000 INFO   [933480] Optimizer pass #9: optimizer score 1.00 -> 2.",
    );
    progress.read_log();
    assert_eq!(progress.unrouted, Some(4));

    std::fs::write(&path, "2026-10-30 01:00:00.000 INFO   [933480] Auto-routing pass #2 on board 'b' was completed in 1.00 seconds with score 1.00 (50 unrouted and 3 violations), using 1.00 CPU seconds.\n").unwrap();
    progress.read_log();
    assert_eq!(progress.unrouted, Some(50));
    assert_eq!(
        progress.activity.as_deref(),
        Some("pass 2: 50 unrouted, 3 violations")
    );
}

#[test]
fn the_last_unrouted_count_of_the_job_is_found() {
    let routing = "\
2026-10-29 17:52:54.000 INFO   [A3AA32] Auto-routing pass #8 on board 'a' was completed in 16.00 seconds with score 964.79 (4 unrouted and 218 violations), using 1.00 CPU seconds.
2026-10-29 17:52:55.000 DEBUG  [A3AA32]   Net 'SCK2' has 4 incomplete(s)
2026-10-29 17:52:56.000 INFO   [B00000] Auto-routing pass #2 on board 'b' was completed in 1.00 seconds with score 1.00 (50 unrouted and 3 violations), using 1.00 CPU seconds.
";
    assert_eq!(latest_unrouted(routing, "[A3AA32]"), Some(4));
    let optimizing = format!(
        "{routing}2026-10-29 17:54:26.961 INFO   [A3AA32] Optimization stage started on board 'c'. Baseline router score: 980.71, optimizer score: 71.70, incomplete connections: 0, clearance violations: 218.\n"
    );
    assert_eq!(latest_unrouted(&optimizing, "[A3AA32]"), Some(0));
    assert_eq!(latest_unrouted(routing, "[C11111]"), None);
}

#[test]
fn job_tag_is_the_upper_cased_id_prefix() {
    assert_eq!(
        JobProgress::new("a3aa32eb-5b14-4a2b-8742-6b44c34d63bb").tag,
        "[A3AA32]"
    );
}

#[test]
fn nested_and_text_wrapped_identifiers_are_found() {
    let value = expand_text_content(json!({
        "content": [{ "type": "text", "text": "{\"data\":{\"sessionId\":\"abc\"}}" }]
    }));
    assert_eq!(find_string(&value, &["sessionId"]), Some("abc".to_string()));
}

#[test]
fn duration_settings_use_documented_shape() {
    assert_eq!(duration_string(5 * 60), "00:05:00");
    assert_eq!(duration_string(25 * 60 * 60), "25:00:00");
}

#[test]
fn optimizer_settings_out_of_range_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&jar, "").unwrap();
    std::fs::write(&dsn, "").unwrap();
    let settings = |passes, threshold| RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: None,
        optimizer_max_passes: passes,
        optimizer_improvement_threshold: threshold,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: None,
        poll_interval: Duration::from_secs(3),
        overall_timeout: Duration::from_secs(900),
    };
    for (passes, threshold) in [
        (None, None),
        (Some(1), Some(0.0)),
        (None, Some(0.1)),
        (Some(100), Some(100.0)),
    ] {
        validate_inputs(&jar, &dsn, &ses, &settings(passes, threshold)).unwrap();
    }
    for (passes, threshold, named) in [
        (Some(0), None, "optimizer_max_passes"),
        (Some(101), None, "optimizer_max_passes"),
        (None, Some(-0.1), "optimizer_improvement_threshold"),
        (None, Some(100.1), "optimizer_improvement_threshold"),
        (None, Some(f64::NAN), "optimizer_improvement_threshold"),
        (None, Some(0.05), "as a fraction"),
        (None, Some(0.099), "as a fraction"),
    ] {
        let error = validate_inputs(&jar, &dsn, &ses, &settings(passes, threshold))
            .unwrap_err()
            .to_string();
        assert!(error.contains(named), "{passes:?} {threshold:?}: {error}");
    }
    let with_router_threshold = |named, routed: f64| RouteSettings {
        router_settings: json!({ "optimizer": { "improvement_threshold": routed } })
            .as_object()
            .cloned(),
        ..settings(None, named)
    };
    let error = validate_inputs(&jar, &dsn, &ses, &with_router_threshold(None, 0.05))
        .unwrap_err()
        .to_string();
    assert!(error.contains(ROUTER_SETTINGS_THRESHOLD), "{error}");
    assert!(error.contains("as a fraction"), "{error}");
    for (named, routed) in [(None, 0.0), (None, 0.1), (Some(2.5), 0.05)] {
        validate_inputs(&jar, &dsn, &ses, &with_router_threshold(named, routed)).unwrap();
    }
}

fn with_router_settings(router_settings: Value) -> RouteSettings {
    RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: None,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: router_settings.as_object().cloned(),
        poll_interval: Duration::from_secs(3),
        overall_timeout: Duration::from_secs(900),
    }
}

#[test]
fn negative_router_settings_are_named_by_path() {
    let settings = with_router_settings(json!({
        "scoring": { "via_costs": -5, "plane_via_costs": 5 },
        "layers": [{ "bend_cost": 0.0 }, { "bend_cost": -0.5 }],
        "plane_nets": ["GND"],
        "fanout": { "min_escape_length_mm": 2.5 },
        "neck_width_um": -0.0
    }));
    let negative: Vec<String> = negative_settings_sent(&settings)
        .iter()
        .map(|(path, value)| format!("{path} is {value}"))
        .collect();
    assert_eq!(
        negative,
        [
            "router_settings.layers[1].bend_cost is -0.5",
            "router_settings.scoring.via_costs is -5"
        ]
    );
}

#[test]
fn negative_router_settings_a_named_argument_replaces_are_not_sent() {
    let settings = RouteSettings {
        max_passes: Some(4),
        optimizer_improvement_threshold: Some(1.0),
        plane_nets: Some(vec!["GND".to_string()]),
        ..with_router_settings(json!({
            "autorouter": { "max_passes": -1, "max_threads": -2 },
            "optimizer": { "improvement_threshold": -3 },
            "plane_nets": [-4]
        }))
    };
    let negative = negative_settings_sent(&settings);
    assert_eq!(
        negative,
        [(
            "router_settings.autorouter.max_threads".to_string(),
            Number::from(-2)
        )]
    );
    // What is reported is what job_settings_body really sends.
    let sent = job_settings_body(&settings);
    assert_eq!(sent["autorouter"]["max_threads"], json!(-2));
    assert_eq!(sent["autorouter"]["max_passes"], json!(4));
    assert_eq!(sent["optimizer"]["improvement_threshold"], json!(1.0));
    assert_eq!(sent["plane_nets"], json!(["GND"]));
}

#[test]
fn negative_router_settings_are_refused_before_java() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&jar, "").unwrap();
    std::fs::write(&dsn, "").unwrap();
    let refused = with_router_settings(json!({
        "scoring": { "via_costs": -5 },
        "optimizer": { "improvement_threshold": -1 }
    }));
    let error = validate_inputs(&jar, &dsn, &ses, &refused)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("router_settings.optimizer.improvement_threshold is -1"),
        "{error}"
    );
    assert!(
        error.contains("router_settings.scoring.via_costs is -5"),
        "{error}"
    );
    assert!(error.contains("must not be negative"), "{error}");
    let accepted = with_router_settings(json!({ "scoring": { "via_costs": 0 } }));
    validate_inputs(&jar, &dsn, &ses, &accepted).unwrap();
}

#[test]
fn router_settings_pass_through_and_named_arguments_win() {
    let settings = RouteSettings {
        max_passes: Some(7),
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: None,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: Some(
            json!({
                "autorouter": { "max_passes": 99, "max_threads": 4 },
                "scoring": { "via_costs": 80 },
                "hole_clearance_um": 200.0
            })
            .as_object()
            .unwrap()
            .clone(),
        ),
        poll_interval: Duration::from_secs(3),
        overall_timeout: Duration::from_secs(900),
    };
    assert_eq!(
        Value::Object(job_settings_body(&settings)),
        json!({
            "autorouter": { "max_passes": 7, "max_threads": 4 },
            "scoring": { "via_costs": 80 },
            "hole_clearance_um": 200.0
        })
    );
}

#[test]
fn settings_that_did_not_take_are_reported() {
    let sent = json!({
        "autorouter": { "max_passes": 7, "max_pases": 3 },
        "optimizer": { "improvement_threshold": 1 },
        "hole_clearance_um": 200.0,
        "plane_nets": ["GND"],
        "no_such_setting": true
    });
    // Freerouting 2.5.0 wraps the effective settings like this.
    let result = json!({
        "parsedTextContent": [{
            "status": 200,
            "contentType": "application/json",
            "body": {
                "autorouter": { "max_passes": 7, "max_threads": 15 },
                "optimizer": { "improvement_threshold": 1.0 },
                "hole_clearance_um": 0.0,
                "plane_nets": ["GND"]
            }
        }]
    });
    let effective = effective_settings(&result).unwrap();
    assert_eq!(
        settings_mismatches(sent.as_object().unwrap(), effective),
        [
            "autorouter.max_pases: not a Freerouting setting",
            "hole_clearance_um: sent 200.0, effective 0.0",
            "no_such_setting: not a Freerouting setting",
        ]
    );

    // Freerouting 2.5.0 fills in what a layer leaves out and keeps the
    // layers nobody sent: a partial layers array that took is no mismatch.
    let effective = json!({
        "layers": [
            { "bend_cost": 0.5, "preferred_direction_horizontal": true },
            { "bend_cost": 0.0, "preferred_direction_horizontal": false }
        ]
    });
    let effective = effective.as_object().unwrap();
    for (sent, expected) in [
        (json!({ "layers": [{ "bend_cost": 0.5 }] }), vec![]),
        (
            json!({ "layers": [{ "bend_cost": 0.5 }, { "bend_cost": 2.0 }] }),
            vec!["layers[1].bend_cost: sent 2.0, effective 0.0"],
        ),
        (
            json!({ "layers": [{ "bend_kost": 1.0 }] }),
            vec!["layers[0].bend_kost: not a Freerouting setting"],
        ),
        (
            json!({ "layers": [{}, {}, { "bend_cost": 1.0 }] }),
            vec![r#"layers[2]: sent {"bend_cost":1.0}, not in the effective settings"#],
        ),
        (
            json!({ "layers": { "bend_cost": 0.5 } }),
            vec![concat!(
                r#"layers: sent {"bend_cost":0.5}, effective "#,
                r#"[{"bend_cost":0.5,"preferred_direction_horizontal":true},"#,
                r#"{"bend_cost":0.0,"preferred_direction_horizontal":false}]"#
            )],
        ),
    ] {
        assert_eq!(
            settings_mismatches(sent.as_object().unwrap(), effective),
            expected,
            "{sent}"
        );
    }
}

#[test]
fn job_settings_use_the_keys_freerouting_reads() {
    let settings = RouteSettings {
        max_passes: Some(7),
        optimizer_enabled: Some(true),
        job_timeout_seconds: Some(300),
        optimize_seconds: None,
        optimizer_max_passes: Some(3),
        optimizer_improvement_threshold: Some(0.5),
        plane_nets: Some(vec!["GND".into(), "+3V3".into()]),
        plane_as_obstacle: Some(false),
        router_settings: None,
        poll_interval: Duration::from_secs(3),
        overall_timeout: Duration::from_secs(900),
    };
    // The shape get_effective_settings echoed back from Freerouting 2.5.0.
    assert_eq!(
        Value::Object(job_settings_body(&settings)),
        json!({
            "autorouter": { "max_passes": 7 },
            "optimizer": { "enabled": true, "max_passes": 3, "improvement_threshold": 0.5 },
            "plane_nets": ["GND", "+3V3"],
            "plane_as_obstacle": false,
            "job_timeout": "00:05:00"
        })
    );
    let nothing = RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: None,
        ..settings
    };
    assert!(job_settings_body(&nothing).is_empty());
}

#[test]
fn output_path_is_unique_and_stays_beside_destination() {
    let output = Path::new("build/board.ses");
    let first = temporary_output_path(output).unwrap();
    let second = temporary_output_path(output).unwrap();
    assert_eq!(first.parent(), output.parent());
    assert_ne!(first, second);
    assert!(extension_is(&first, "ses"));
    let name = first.file_name().unwrap().to_string_lossy();
    assert!(name.starts_with(".board.ses.copperpour-"), "{name}");
}

/// The held board's name is shorter than the temporary SES's for any SES
/// name, so wherever the download can write the board, it can be held: a
/// 190-byte SES name leaves the temporary SES 247 bytes of a file name's
/// 255, too few for a suffix after it. Each call's held board has a name
/// of its own, beside the temporary SES and in its scratch pattern.
#[test]
fn the_held_board_name_is_shorter_than_the_temporary_ses_name() {
    let temp = tempfile::tempdir().unwrap();
    for length in [5, 64, 190, 198] {
        let output = temp.path().join(format!("{}.ses", "b".repeat(length - 4)));
        let temporary = temporary_output_path(&output).unwrap();
        let held = held_board_path(&temporary);
        let name = |path: &Path| path.file_name().unwrap().to_str().unwrap().to_string();
        assert!(
            name(&held).len() < name(&temporary).len(),
            "{} for {}",
            name(&held),
            name(&temporary)
        );
        assert!(name(&held).ends_with(".tmp.ses"), "{}", name(&held));
        assert_eq!(held.parent(), temporary.parent());
        assert_ne!(
            held,
            held_board_path(&temporary_output_path(&output).unwrap())
        );
        // On a file system with 255-byte names, the take renames it so.
        #[cfg(unix)]
        {
            std::fs::write(&temporary, "(session board)").unwrap();
            std::fs::rename(&temporary, &held).unwrap_or_else(|error| panic!("{length}: {error}"));
            std::fs::remove_file(&held).unwrap();
        }
    }
}

#[test]
fn server_command_passes_headless_as_a_jvm_option_before_jar() {
    let command = LocalMcpClient::server_command(
        Path::new("freerouting.jar"),
        Path::new("java"),
        ServerPorts::free().unwrap(),
    );
    let arguments: Vec<_> = command.as_std().get_args().collect();
    let jar = arguments.iter().position(|a| *a == "-jar").unwrap();
    assert!(arguments[..jar].contains(&std::ffi::OsStr::new("-Djava.awt.headless=true")));
    assert_eq!(arguments[jar + 1], "freerouting.jar");
}

#[test]
fn jvm_crash_reports_stay_out_of_the_project_directory() {
    let state = tempfile::tempdir().unwrap();
    let directory = state.path().join("freerouting");
    let arguments = jvm_crash_arguments(Some(&directory));
    let mut expected = std::ffi::OsString::from("-XX:ErrorFile=");
    expected.push(directory.join("hs_err_pid%p.log"));
    assert_eq!(arguments, [expected, "-XX:-CreateCoredumpOnCrash".into()]);
    assert!(directory.is_dir());

    let blocked = state.path().join("file");
    std::fs::write(&blocked, "").unwrap();
    let fallback = jvm_crash_arguments(Some(&blocked.join("freerouting")));
    let mut expected = std::ffi::OsString::from("-XX:ErrorFile=");
    expected.push(std::env::temp_dir().join("hs_err_pid%p.log"));
    assert_eq!(fallback[0], expected);
}

#[test]
fn jvm_crash_reports_go_to_the_temporary_directory_without_an_absolute_state_directory() {
    let mut expected = std::ffi::OsString::from("-XX:ErrorFile=");
    expected.push(std::env::temp_dir().join("hs_err_pid%p.log"));
    assert_eq!(jvm_crash_arguments(None)[0], expected);

    let relative = Path::new("relative-state-for-crash-reports/freerouting");
    assert_eq!(jvm_crash_arguments(Some(relative))[0], expected);
    assert!(!Path::new("relative-state-for-crash-reports").exists());
}

#[test]
fn server_command_passes_the_crash_report_options_before_jar() {
    let command = LocalMcpClient::server_command(
        Path::new("freerouting.jar"),
        Path::new("java"),
        ServerPorts::free().unwrap(),
    );
    let arguments: Vec<_> = command.as_std().get_args().collect();
    let jar = arguments.iter().position(|a| *a == "-jar").unwrap();
    let error_file = arguments
        .iter()
        .position(|a| a.to_string_lossy().starts_with("-XX:ErrorFile="))
        .expect("server command sets -XX:ErrorFile");
    assert!(error_file < jar);
    assert!(arguments[..jar].contains(&std::ffi::OsStr::new("-XX:-CreateCoredumpOnCrash")));
    let report = arguments[error_file].to_string_lossy();
    assert!(Path::new(&report["-XX:ErrorFile=".len()..]).is_absolute());
}

/// A Freerouting already running keeps its ports: the next launch gets
/// others, both of them free (#2023).
#[test]
fn each_launch_gets_free_ports_of_its_own() {
    let listen = |port| std::net::TcpListener::bind(("127.0.0.1", port));
    let first = ServerPorts::free().unwrap();
    let _running = [listen(first.api).unwrap(), listen(first.mcp).unwrap()];

    let second = ServerPorts::free().unwrap();

    let _both = [listen(second.api).unwrap(), listen(second.mcp).unwrap()];
}

/// The Java command itself gets those ports: a launch beside a running
/// Freerouting is given neither of its ports (#2023).
#[cfg(unix)]
#[test]
fn a_launch_beside_a_running_freerouting_is_given_other_ports() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let recorded = temp.path().join("arguments.txt");
    std::fs::write(&jar, "not a jar").unwrap();
    let server = format!("printf '%s\\n' \"$@\" > '{}'; exit 1", recorded.display());
    let launch = async || {
        let java = crate::java_runtime::java_executable();
        let started = LocalMcpClient::start(&jar, &java).await;
        assert!(started.is_err(), "the scripted server only exits");
        let arguments = std::fs::read_to_string(&recorded).unwrap();
        std::fs::remove_file(&recorded).unwrap();
        ["--api_server-endpoints=", "--mcp_server-endpoints="].map(|option| {
            let endpoint = arguments.lines().find_map(|a| a.strip_prefix(option));
            let port = endpoint.and_then(|e| e.strip_prefix("http://127.0.0.1:"));
            port.expect(option).parse::<u16>().unwrap()
        })
    };
    let (first, second) = with_fake_java(temp.path(), &server, async {
        let first = launch().await;
        // A port another program took meanwhile is just as unavailable.
        let _running = first.map(|port| std::net::TcpListener::bind(("127.0.0.1", port)));
        (first, launch().await)
    });

    assert!(
        second.iter().all(|port| !first.contains(port)),
        "{first:?} then {second:?}"
    );
}

#[test]
fn a_ses_directory_failure_is_refused_only_when_the_path_is_at_fault() {
    use std::io::ErrorKind;
    let refused = |kind: ErrorKind| {
        let error = ses_directory_error(Path::new("out"), kind.into());
        super::super::routing_failed(error).ok()
    };
    for kind in [
        ErrorKind::PermissionDenied,
        ErrorKind::ReadOnlyFilesystem,
        ErrorKind::NotADirectory,
        ErrorKind::AlreadyExists,
    ] {
        assert!(refused(kind).is_some(), "{kind:?}");
    }
    assert!(refused(ErrorKind::StorageFull).is_none());
}

/// A file where the SES folder should go, or a folder that takes no file,
/// is refused on `ses_output_path` before Freerouting starts.
#[cfg(unix)]
#[test]
fn a_ses_directory_that_cannot_be_written_to_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let file = temp.path().join("file");
    let read_only = temp.path().join("read-only");
    let launched = temp.path().join("launched");
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();
    std::fs::write(&file, "").unwrap();
    std::fs::create_dir(&read_only).unwrap();
    std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o555)).unwrap();
    let settings = RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: None,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: None,
        poll_interval: Duration::from_secs(2),
        overall_timeout: Duration::from_secs(30),
    };
    for directory in [&file, &read_only] {
        // Root writes to a folder whatever its permission bits say.
        if std::fs::write(directory.join("probe"), "").is_ok() {
            continue;
        }
        let error = with_fake_java(
            temp.path(),
            &format!("touch '{}'; exit 1", launched.display()),
            route_local(&jar, &dsn, &directory.join("board.ses"), &settings),
        )
        .expect_err("no SES can be written there");

        let refused = InputRefused::in_error(&error).expect("a typed refusal");
        assert!(
            matches!(&refused.kind, ToolErrorKind::InvalidArgument { field, .. }
                if field == "ses_output_path"),
            "{:?}",
            refused.kind
        );
        assert!(!launched.exists(), "Freerouting was started");
    }
}

#[test]
fn unauthenticated_servers_are_forced_to_loopback() {
    let arguments = server_arguments(ServerPorts {
        api: 41864,
        mcp: 41964,
    });
    for expected in [
        "--api_server.authentication.enabled=false",
        "--api_server-endpoints=http://127.0.0.1:41864",
        "--mcp_server.authentication.enabled=false",
        "--mcp_server-endpoints=http://127.0.0.1:41964",
    ] {
        assert!(arguments.iter().any(|a| a == expected), "{expected}");
    }
    assert!(
        !arguments
            .iter()
            .any(|argument| argument.contains("0.0.0.0"))
    );
}

#[test]
fn required_tool_schema_drift_is_refused_before_routing() {
    let object = |properties: Value, required: Value| json!({ "type": "object", "properties": properties, "required": required });
    let mut tools = BTreeMap::new();
    tools.insert("enqueue_job".into(), object(json!({"body": object(json!({"session_id": {"type":"string"}}), json!(["session_id"]))}), json!(["body"])));
    tools.insert(
        "upload_job_input_from_local_file".into(),
        object(
            json!({"jobId":{"type":"string"},"filePath":{"type":"string"}}),
            json!(["jobId", "filePath"]),
        ),
    );
    tools.insert(
        "start_job".into(),
        object(
            json!({"path": object(json!({"jobId":{"type":"string"}}), json!(["jobId"]))}),
            json!(["path"]),
        ),
    );
    tools.insert("get_job_details".into(), tools["start_job"].clone());
    tools.insert(
        "download_job_output_to_local_file".into(),
        tools["upload_job_input_from_local_file"].clone(),
    );
    validate_tool_contracts(&tools).unwrap();

    tools.get_mut("start_job").unwrap()["properties"]["path"]["required"] = json!([]);
    let error = validate_tool_contracts(&tools).unwrap_err().to_string();
    assert!(
        error.contains("start_job") && error.contains("path.jobId"),
        "{error}"
    );
}

/// A server scripted in sh, run behind [`with_fake_java`], whose job ends
/// in `state` on the first poll. On download it writes a board to the
/// path it is given and, like another process during the run, `log`.
#[cfg(unix)]
fn log_appears_during_the_run(state: &str, log: &Path) -> String {
    format!(
        r#"while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"initialize"'*) result='{{"protocolVersion":"2025-06-18"}}' ;;
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *get_job_details*) printf 'another run' > '{log}'; result='{{"state":"{state}"}}' ;;
    *download_job_output_to_local_file*)
      file=$(printf '%s' "$line" | sed -n 's/.*"filePath":"\([^"]*\)".*/\1/p')
      printf '(session board)' > "$file"; result='{{}}' ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$result"
done"#,
        tools = conforming_tools_list(),
        log = log.display(),
    )
}

#[cfg(unix)]
fn one_poll_settings() -> RouteSettings {
    RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: None,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: None,
        // The least poll interval route_local accepts.
        poll_interval: Duration::from_secs(2),
        overall_timeout: Duration::from_secs(30),
    }
}

/// Names in `dir` that look like a temporary SES.
#[cfg(unix)]
fn temporary_ses_left(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp.ses"))
        .collect()
}

/// A diagnostics log that appears during a run that routes: the board
/// is delivered at the requested path, no temporary SES is left behind,
/// the log is not replaced, and the reason it was not written is reported.
#[cfg(unix)]
#[test]
fn a_log_that_appears_during_the_run_does_not_cost_the_routed_board() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    let log = diagnostics_path(&ses);
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();

    let evidence = with_fake_java(
        temp.path(),
        &log_appears_during_the_run("COMPLETED", &log),
        route_local(&jar, &dsn, &ses, &one_poll_settings()),
    )
    .expect("the log does not fail a routed job");

    assert_eq!(std::fs::read_to_string(&ses).unwrap(), "(session board)");
    assert_eq!(evidence.ses_bytes, "(session board)".len() as u64);
    assert_eq!(temporary_ses_left(temp.path()), Vec::<String>::new());
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "another run");
    assert_eq!(evidence.diagnostics_path, None);
    let reason = evidence.diagnostics_error.expect("the reason is reported");
    assert!(
        reason.contains("diagnostics output already exists"),
        "{reason}"
    );
}

/// The same log during a run that fails: the error still starts with the
/// job's cause, says why stderr was not saved, ends with the end of
/// stderr, and no temporary SES is left behind.
#[cfg(unix)]
#[test]
fn a_log_that_appears_during_a_failed_run_does_not_hide_its_cause() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    let log = diagnostics_path(&ses);
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();

    let error = with_fake_java(
        temp.path(),
        &log_appears_during_the_run("FAILED", &log),
        route_local(&jar, &dsn, &ses, &one_poll_settings()),
    )
    .expect_err("a FAILED job is an error");

    let message = format!("{error:#}");
    assert!(
        message.starts_with("Freerouting job job123 ended in state FAILED"),
        "{message}"
    );
    assert!(
        message.contains(
            "Freerouting stderr not saved: Freerouting diagnostics output already exists"
        ),
        "{message}"
    );
    assert!(message.ends_with("last stderr line"), "{message}");
    assert!(!ses.exists());
    assert_eq!(temporary_ses_left(temp.path()), Vec::<String>::new());
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "another run");
}

#[tokio::test]
async fn stderr_diagnostics_are_preserved_beside_the_requested_output() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("board.ses");
    let path = write_diagnostics(&output, "router failed at pass 3")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "router failed at pass 3"
    );
}

#[test]
fn stderr_in_errors_is_cut_to_its_last_lines() {
    let long: String = (1..=40)
        .map(|n| format!("2026-10-29 INFO line {n}\n"))
        .collect();
    let tail = stderr_tail(&long);
    assert!(tail.starts_with("2026-10-29 INFO line 29"), "{tail}");
    assert!(tail.ends_with("line 40"), "{tail}");
    let wide = "é".repeat(5000);
    let cut = stderr_tail(&wide);
    assert_eq!(cut.chars().count(), 2003);
    assert!(cut.starts_with("..."), "{cut}");
    assert_eq!(stderr_tail("short"), "short");
}

/// Freerouting's stderr when its MCP port is taken, shaped like the one in
/// the review of #356: the header, 22 frames, a `Caused by:` and its
/// frames. The last 12 lines start inside the first trace's frames.
fn port_taken_stderr() -> String {
    let mut lines = vec![
        "2026-11-09 10:00:00 INFO   Freerouting v2.1.0".to_string(),
        "2026-11-09 10:00:01 ERROR  Error starting MCP server".to_string(),
        "java.io.IOException: Failed to bind to /127.0.0.1:37865".to_string(),
    ];
    // A frame whose method names an exception is still a frame.
    lines.push("\tat example.Server.rethrowException(Server.java:9)".to_string());
    lines.extend((1..=21).map(|n| format!("\tat example.Server.frame{n}(Server.java:{n})")));
    lines.push("Caused by: java.net.BindException: Address already in use".to_string());
    lines.extend((1..=6).map(|n| format!("\tat example.Socket.frame{n}(Socket.java:{n})")));
    lines.push("\t... 16 more".to_string());
    lines.join("\n")
}

/// Without a log file, the header the 12-line tail drops goes in front of
/// it; frames, `Caused by:` and `... N more` are not headers.
#[test]
fn a_start_error_keeps_the_stderr_header_of_the_last_stack_trace() {
    let stderr = port_taken_stderr();
    assert_eq!(
        stderr_header(&stderr).as_deref(),
        Some(
            "2026-11-09 10:00:01 ERROR  Error starting MCP server\n\
                 java.io.IOException: Failed to bind to /127.0.0.1:37865"
        )
    );
    let message = format!(
        "{:#}",
        with_stderr_tail(anyhow::anyhow!("no answer"), &stderr, None)
    );
    assert!(
        message.starts_with(
            "no answer\nFreerouting stderr, last lines:\n\
                 2026-11-09 10:00:01 ERROR  Error starting MCP server\n\
                 java.io.IOException: Failed to bind to /127.0.0.1:37865\n...\n\
                 \tat example.Server.frame18("
        ),
        "{message}"
    );
    assert!(message.ends_with("\t... 16 more"), "{message}");
    assert!(!message.contains("INFO"), "{message}");

    // A log file holds all of stderr: the tail alone, as before.
    let logged = format!(
        "{:#}",
        with_stderr_tail(anyhow::anyhow!("no answer"), &stderr, Some("/w/b.log"))
    );
    assert!(!logged.contains("Failed to bind"), "{logged}");
}

#[test]
fn a_stderr_header_is_only_what_the_tail_leaves_out() {
    // The tail holds every line: nothing to add.
    let short = "ERROR  Error starting MCP server\njava.io.IOException: bind";
    assert_eq!(stderr_header(short), None);
    // Left-out lines that name no error: nothing to add.
    let banner: String = (1..=40).map(|n| format!("INFO banner {n}\n")).collect();
    assert_eq!(stderr_header(&banner), None);
    // Only the last header, and only the line right before it.
    let stderr: String = [
        "java.lang.IllegalStateException: an older one",
        "INFO between",
        "java.lang.OutOfMemoryError: Java heap space",
    ]
    .iter()
    .map(|line| format!("{line}\n"))
    .chain((1..=12).map(|n| format!("INFO after {n}\n")))
    .collect();
    assert_eq!(
        stderr_header(&stderr).as_deref(),
        Some("java.lang.OutOfMemoryError: Java heap space")
    );
    // `Caused by:` is not a header: the exception line above it is.
    let caused: String = [
        "java.lang.RuntimeException: outer",
        "Caused by: java.net.BindException: inner",
    ]
    .iter()
    .map(|line| format!("{line}\n"))
    .chain((1..=12).map(|n| format!("INFO after {n}\n")))
    .collect();
    assert_eq!(
        stderr_header(&caused).as_deref(),
        Some("java.lang.RuntimeException: outer")
    );
    // A log line at level ERROR is a header on its own.
    let logged: String = std::iter::once("INFO start\n2026-11-09 ERROR  could not start\n")
        .map(str::to_string)
        .chain((1..=12).map(|n| format!("INFO after {n}\n")))
        .collect();
    assert_eq!(
        stderr_header(&logged).as_deref(),
        Some("2026-11-09 ERROR  could not start")
    );
    // A header line is cut to 500 characters.
    let wide: String = std::iter::once(format!("java.lang.Exception: {}\n", "x".repeat(900)))
        .chain((1..=12).map(|n| format!("INFO after {n}\n")))
        .collect();
    assert_eq!(stderr_header(&wide).unwrap().chars().count(), 500);
}

/// The cause comes first, the banner's start is left out, and the file
/// holding all of stderr is named.
#[test]
fn an_error_puts_its_cause_before_the_end_of_stderr() {
    let stderr: String = (1..=40)
        .map(|n| format!("banner line {n}\n"))
        .chain(["java.lang.OutOfMemoryError: Java heap space\n".to_string()])
        .collect();
    let error = with_stderr_tail(
        anyhow::anyhow!("job ended").context("Freerouting job abc ended in state FAILED"),
        &stderr,
        Some("/work/board.freerouting.log"),
    );
    let message = format!("{error:#}");
    assert!(
        message.starts_with("Freerouting job abc ended in state FAILED: job ended\n"),
        "{message}"
    );
    assert!(
        message.contains("all of it in /work/board.freerouting.log"),
        "{message}"
    );
    assert!(
        message.ends_with("java.lang.OutOfMemoryError: Java heap space"),
        "{message}"
    );
    assert!(!message.contains("banner line 29\n"), "{message}");
    assert!(message.contains("banner line 30"), "{message}");

    let bare = with_stderr_tail(anyhow::anyhow!("no answer"), "", None);
    assert_eq!(format!("{bare:#}"), "no answer");
}

/// Runs `run` with `JAVA_HOME` pointing at a fake `java` that writes 40
/// banner lines and a last line to stderr, then runs `server` (sh).
#[cfg(unix)]
fn with_fake_java<T>(temp: &Path, server: &str, run: impl std::future::Future<Output = T>) -> T {
    with_fake_java_timings(
        temp,
        server,
        TestTimings {
            poll_interval: Some(Duration::from_millis(10)),
            ..Default::default()
        },
        run,
    )
}

#[cfg(unix)]
fn with_fake_java_timings<T>(
    temp: &Path,
    server: &str,
    timings: TestTimings,
    run: impl std::future::Future<Output = T>,
) -> T {
    use std::os::unix::fs::PermissionsExt;
    let bin = temp.join("jdk").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let java = bin.join("java");
    std::fs::write(
        &java,
        format!(
            "#!/bin/sh\n\
                 for last; do :; done\n\
                 if [ \"$last\" = -version ]; then echo 'openjdk version \"25\"' >&2; exit 0; fi\n\
                 i=1; while [ $i -le 40 ]; do echo \"banner line $i\" >&2; i=$((i+1)); done\n\
                 echo 'last stderr line' >&2\n\
                 {server}\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _env = crate::java_runtime::JAVA_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let previous = std::env::var_os("JAVA_HOME");
    // SAFETY: serialized by `JAVA_ENV_LOCK` held across this block.
    unsafe { std::env::set_var("JAVA_HOME", temp.join("jdk")) };
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(with_test_timings(timings, run));
    match previous {
        // SAFETY: serialized by `JAVA_ENV_LOCK` held across this block.
        Some(value) => unsafe { std::env::set_var("JAVA_HOME", value) },
        // SAFETY: serialized by `JAVA_ENV_LOCK` held across this block.
        None => unsafe { std::env::remove_var("JAVA_HOME") },
    }
    result
}

/// `job_timeout_seconds` reached is the caller's limit, not a crash.
#[cfg(unix)]
#[test]
fn a_job_that_reaches_its_own_limit_is_blocked() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let tools = conforming_tools_list();
    let server = format!(
        r#"while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"initialize"'*) result='{{"protocolVersion":"2025-06-18"}}' ;;
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *get_job_details*) result='{{"state":"TIMED_OUT"}}' ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$result"
done"#
    );
    let settings = RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: None,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: None,
        // The least route_local accepts; TIMED_OUT comes on the first poll.
        poll_interval: Duration::from_secs(2),
        overall_timeout: Duration::from_secs(30),
    };
    let error = with_fake_java(
        temp.path(),
        &server,
        route_local(&jar, &dsn, &ses, &settings),
    )
    .expect_err("a TIMED_OUT job has no board");

    let refusal = super::super::routing_failed(error).expect("a refusal, not a handler error");
    let body = serde_json::to_string(&refusal).unwrap();
    assert!(body.contains("plan_blocked"), "{body}");
    assert!(body.contains("ended in state TIMED_OUT"), "{body}");
    assert!(body.contains("increase job_timeout_seconds"), "{body}");
    assert!(!ses.exists());
}

/// The error of a job that failed starts with its cause and ends with the
/// last lines of stderr, and names the log that holds all of it.
#[cfg(unix)]
#[test]
fn a_failed_job_reports_its_cause_before_the_end_of_stderr() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&dsn, "(pcb board)").unwrap();
    let tools = conforming_tools_list();
    let server = format!(
        r#"while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"initialize"'*) result='{{"protocolVersion":"2025-06-18"}}' ;;
    *'"tools/list"'*) result='{tools}' ;;
    *create_session*) result='{{"sessionId":"s1"}}' ;;
    *enqueue_job*) result='{{"jobId":"job123"}}' ;;
    *get_job_details*) result='{{"state":"FAILED"}}' ;;
    *) result='{{}}' ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$result"
done"#
    );
    let settings = RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: None,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: None,
        // The least route_local accepts; FAILED comes on the first poll.
        poll_interval: Duration::from_secs(2),
        overall_timeout: Duration::from_secs(30),
    };
    let error = with_fake_java(
        temp.path(),
        &server,
        route_local(&jar, &dsn, &ses, &settings),
    )
    .expect_err("a FAILED job is an error");

    let message = format!("{error:#}");
    assert!(super::super::routing_failed(error).is_err());
    let log = diagnostics_path(&ses);
    assert!(
        message.starts_with("Freerouting job job123 ended in state FAILED\n"),
        "{message}"
    );
    assert!(
        message.contains(&format!("all of it in {}", log.display())),
        "{message}"
    );
    assert!(message.ends_with("last stderr line"), "{message}");
    assert!(message.contains("banner line 30\n"), "{message}");
    assert!(!message.contains("banner line 29\n"), "{message}");
    let full = std::fs::read_to_string(&log).unwrap();
    assert!(full.contains("banner line 1\n"), "{full}");
}

/// A server that dies before answering `initialize`: the cause first,
/// then the end of stderr.
#[cfg(unix)]
#[test]
fn a_server_that_does_not_start_reports_its_cause_before_the_end_of_stderr() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    std::fs::write(&jar, "not a jar").unwrap();
    let probe = with_fake_java(temp.path(), "exit 1", async {
        probe_local(&jar, &crate::java_runtime::java_executable()).await
    });

    let message = probe.error.expect("the start failed");
    assert!(!message.starts_with("Freerouting stderr"), "{message}");
    assert!(
        message.contains("\nFreerouting stderr, last lines:\n"),
        "{message}"
    );
    assert!(message.ends_with("last stderr line"), "{message}");
    assert!(!message.contains("banner line 29\n"), "{message}");
}

/// A server that fails to bind its port: the error keeps the exception
/// line the 12-line tail leaves out.
#[cfg(unix)]
#[test]
fn a_server_that_does_not_start_keeps_its_stderr_header() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let trace = temp.path().join("trace.txt");
    std::fs::write(&jar, "not a jar").unwrap();
    std::fs::write(&trace, port_taken_stderr()).unwrap();
    let server = format!("cat '{}' >&2; exit 1", trace.display());
    let probe = with_fake_java(temp.path(), &server, async {
        probe_local(&jar, &crate::java_runtime::java_executable()).await
    });

    let message = probe.error.expect("the start failed");
    assert!(
        message.contains(
            "\nFreerouting stderr, last lines:\n\
                 2026-11-09 10:00:01 ERROR  Error starting MCP server\n\
                 java.io.IOException: Failed to bind to /127.0.0.1:37865\n...\n"
        ),
        "{message}"
    );
    assert!(message.ends_with("\t... 16 more"), "{message}");
}

/// Optional local parity check for Freerouting's actual stdio MCP state
/// machine. CI does not install Java or Freerouting.
#[tokio::test]
#[ignore = "requires Java and FREEROUTING_JAR"]
async fn native_mcp_routes_the_export_fixture() {
    let jar = PathBuf::from(std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"));
    let source = include_str!(
        "../../../../../copperpour-core/tests/fixtures/specctra_two_resistors.kicad_pcb"
    );
    let temp = tempfile::tempdir().unwrap();
    let board = temp.path().join("board.kicad_pcb");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&board, source).unwrap();
    let export = crate::specctra::export_dsn(&board, source, &routing_rules()).unwrap();
    std::fs::write(&dsn, export.dsn).unwrap();

    let evidence = route_local(
        &jar,
        &dsn,
        &ses,
        &RouteSettings {
            max_passes: Some(2),
            optimizer_enabled: Some(false),
            job_timeout_seconds: Some(300),
            optimize_seconds: None,
            optimizer_max_passes: None,
            optimizer_improvement_threshold: None,
            plane_nets: None,
            plane_as_obstacle: None,
            router_settings: None,
            poll_interval: Duration::from_secs(2),
            overall_timeout: Duration::from_secs(300),
        },
    )
    .await
    .unwrap();
    assert_eq!(evidence.final_state, "COMPLETED");
    assert!(evidence.ses_bytes > 0);
    assert!(ses.is_file());
    // The count comes from Freerouting's own log, found where this
    // platform's Freerouting writes it (#1501).
    assert_eq!(
        evidence.unrouted,
        Some(0),
        "log: {:?}",
        evidence.freerouting_log
    );
}

/// Two Freeroutings at once each serve their own session: on shared ports
/// the second did not start, or answered from the first (#2023).
#[tokio::test]
#[ignore = "requires Java and FREEROUTING_JAR"]
async fn native_mcp_runs_two_servers_at_once() {
    let jar = PathBuf::from(std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"));
    let java = crate::java_runtime::java_executable();
    let (first, second) = tokio::join!(
        LocalMcpClient::start(&jar, &java),
        LocalMcpClient::start(&jar, &java)
    );
    let (mut first, mut second) = (first.unwrap(), second.unwrap());
    first.call_tool("create_session", json!({})).await.unwrap();
    // The second outlives the first, so it does not depend on it.
    first.close().await;
    second.call_tool("create_session", json!({})).await.unwrap();
    second.close().await;
}

/// Freerouting's own server, once it lists `upload_job_kicad_file`, takes
/// the custom rules file: a file it reads routes, one it cannot read is
/// refused at the upload with its reader's message. A JAR without it
/// (2.6.0 and earlier) is refused both before a job is created. The
/// unterminated file, which `route_specctra_dsn` refuses before routing,
/// is handed over here as it is, so that Freerouting's reader answers.
#[tokio::test]
#[ignore = "requires Java and FREEROUTING_JAR"]
async fn native_mcp_takes_the_custom_rules_file_or_is_refused_it() {
    let jar = PathBuf::from(std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"));
    let java = crate::java_runtime::java_executable();
    let mut probe = LocalMcpClient::start(&jar, &java).await.unwrap();
    let takes = probe
        .list_tools()
        .await
        .unwrap()
        .contains_key("upload_job_kicad_file");
    probe.close().await;
    let source = include_str!(
        "../../../../../copperpour-core/tests/fixtures/specctra_two_resistors.kicad_pcb"
    );
    for (rules, readable) in [
        (
            "(version 1)\n(rule \"wide\" (constraint clearance (min 0.3mm)))\n",
            true,
        ),
        ("(version 1)\n(rule unterminated", false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let board = temp.path().join("board.kicad_pcb");
        let dsn = temp.path().join("board.dsn");
        let ses = temp.path().join("board.ses");
        std::fs::write(&board, source).unwrap();
        let export = crate::specctra::export_dsn(&board, source, &routing_rules()).unwrap();
        std::fs::write(&dsn, export.dsn).unwrap();
        let custom_rules = if readable {
            custom_rules_in(temp.path(), rules)
        } else {
            let path = temp.path().join("board.kicad_dru");
            std::fs::write(&path, rules).unwrap();
            CustomRulesFile {
                path,
                breakable: Some("the rules file does not parse".to_string()),
            }
        };

        let result = super::route_local(
            &jar,
            &dsn,
            &ses,
            &RouteSettings {
                max_passes: Some(2),
                optimizer_enabled: Some(false),
                job_timeout_seconds: Some(300),
                optimize_seconds: None,
                optimizer_max_passes: None,
                optimizer_improvement_threshold: None,
                plane_nets: None,
                plane_as_obstacle: None,
                router_settings: None,
                poll_interval: Duration::from_secs(2),
                overall_timeout: Duration::from_secs(300),
            },
            &Map::new(),
            Some(&custom_rules),
        )
        .await;
        match (takes, readable) {
            (true, true) => {
                let evidence = result.unwrap();
                assert_eq!(evidence.final_state, "COMPLETED");
                assert!(ses.is_file());
            }
            (true, false) => {
                let error = format!("{:#}", result.unwrap_err());
                assert!(
                    error.contains("Couldn't read the KiCad file 'board.kicad_dru'"),
                    "{error}"
                );
                assert!(!ses.exists());
            }
            (false, _) => {
                let error = result.unwrap_err();
                let refused = InputRefused::in_error(&error)
                    .unwrap_or_else(|| panic!("a typed refusal, not: {error:#}"));
                assert!(
                    matches!(refused.kind, ToolErrorKind::PlanBlocked { .. }),
                    "{error:#}"
                );
                assert!(!ses.exists());
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires Java and FREEROUTING_JAR"]
async fn overall_timeout_closes_child_and_removes_partial_output() {
    let jar = PathBuf::from(std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"));
    let source = include_str!(
        "../../../../../copperpour-core/tests/fixtures/specctra_two_resistors.kicad_pcb"
    );
    let temp = tempfile::tempdir().unwrap();
    let board = temp.path().join("board.kicad_pcb");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&board, source).unwrap();
    let export = crate::specctra::export_dsn(&board, source, &routing_rules()).unwrap();
    std::fs::write(&dsn, export.dsn).unwrap();

    let error = format!(
        "{:#}",
        route_local(
            &jar,
            &dsn,
            &ses,
            &RouteSettings {
                max_passes: Some(100),
                optimizer_enabled: Some(true),
                job_timeout_seconds: Some(300),
                optimize_seconds: None,
                optimizer_max_passes: None,
                optimizer_improvement_threshold: None,
                plane_nets: None,
                plane_as_obstacle: None,
                router_settings: None,
                poll_interval: Duration::from_secs(5),
                overall_timeout: Duration::from_millis(100),
            },
        )
        .await
        .unwrap_err()
    );
    assert!(error.contains("overall timeout"), "{error}");
    let pid = LAST_CHILD_PID.load(Ordering::SeqCst);
    assert!(
        wait_for_process_exit(pid).await,
        "Freerouting child {pid} survived timeout"
    );
    assert!(!ses.exists());
    assert!(
        std::fs::read_dir(temp.path()).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".tmp.ses")),
        "timeout left a temporary SES"
    );
}

#[tokio::test]
#[ignore = "requires Java and FREEROUTING_JAR"]
async fn cancelling_route_reaps_the_owned_child() {
    let jar = PathBuf::from(std::env::var_os("FREEROUTING_JAR").expect("set FREEROUTING_JAR"));
    let source = include_str!(
        "../../../../../copperpour-core/tests/fixtures/specctra_two_resistors.kicad_pcb"
    );
    let temp = tempfile::tempdir().unwrap();
    let board = temp.path().join("board.kicad_pcb");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&board, source).unwrap();
    let export = crate::specctra::export_dsn(&board, source, &routing_rules()).unwrap();
    std::fs::write(&dsn, export.dsn).unwrap();

    LAST_CHILD_PID.store(0, Ordering::SeqCst);
    let task = tokio::spawn(async move {
        route_local(
            &jar,
            &dsn,
            &ses,
            &RouteSettings {
                max_passes: Some(100),
                optimizer_enabled: Some(true),
                job_timeout_seconds: Some(300),
                optimize_seconds: None,
                optimizer_max_passes: None,
                optimizer_improvement_threshold: None,
                plane_nets: None,
                plane_as_obstacle: None,
                router_settings: None,
                poll_interval: Duration::from_secs(5),
                overall_timeout: Duration::from_secs(300),
            },
        )
        .await
    });
    let pid = loop {
        let pid = LAST_CHILD_PID.load(Ordering::SeqCst);
        if pid != 0 {
            break pid;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    task.abort();
    let _ = task.await;
    assert!(
        wait_for_process_exit(pid).await,
        "Freerouting child {pid} survived cancellation"
    );
}

#[test]
fn existing_diagnostics_are_refused_before_routing() {
    let temp = tempfile::tempdir().unwrap();
    let jar = temp.path().join("freerouting.jar");
    let dsn = temp.path().join("board.dsn");
    let ses = temp.path().join("board.ses");
    std::fs::write(&jar, "").unwrap();
    std::fs::write(&dsn, "").unwrap();
    let settings = RouteSettings {
        max_passes: None,
        optimizer_enabled: None,
        job_timeout_seconds: None,
        optimize_seconds: None,
        optimizer_max_passes: None,
        optimizer_improvement_threshold: None,
        plane_nets: None,
        plane_as_obstacle: None,
        router_settings: None,
        poll_interval: Duration::from_secs(3),
        overall_timeout: Duration::from_secs(900),
    };
    validate_inputs(&jar, &dsn, &ses, &settings).unwrap();

    std::fs::write(diagnostics_path(&ses), "previous run").unwrap();
    let error = validate_inputs(&jar, &dsn, &ses, &settings)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("diagnostics output already exists"),
        "{error}"
    );
}
