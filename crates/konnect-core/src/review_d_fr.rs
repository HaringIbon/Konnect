// Review D (full Rust review, chunk D): counterexamples for freerouting_mcp.rs
// and route_log.rs. Included as a child module of freerouting_mcp.rs.
use super::*;

const JAR: &str = "/home/ubuntu/Projects/kicad/tools/freerouting/freerouting-2.3.0.jar";

fn quick(overall: Duration) -> RouteSettings {
    RouteSettings {
        max_passes: Some(2),
        optimizer_enabled: Some(false),
        freerouting_fanout: false,
        optimizer_improvement_threshold: None,
        optimizer_max_passes: None,
        pull_tight_accuracy: None,
        job_timeout_seconds: Some(60),
        poll_interval: Duration::from_secs(2),
        overall_timeout: overall,
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
    v.sort();
    v
}

/// D1: a `<ses>.freerouting.log` left by an earlier failed run with the same
/// output name passes `validate_inputs`, the job routes to the end, and then
/// `write_diagnostics` refuses: the finished route is lost and the temporary
/// SES stays in the directory.
#[tokio::test]
#[ignore = "review D: needs java and the Freerouting 2.3.0 jar"]
async fn review_d_leftover_log_loses_a_finished_route_and_leaks_the_temp_ses() {
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("board.dsn");
    std::fs::write(&dsn, include_str!("../tests/fixtures/specctra_two_resistors.native-kicad-10.dsn")).unwrap();
    let ses = temp.path().join("board.ses");
    std::fs::write(temp.path().join("board.freerouting.log"), "log of an earlier run that timed out").unwrap();
    let result = route_local(Path::new(JAR), &dsn, &ses, &quick(Duration::from_secs(120))).await;
    let left = names(temp.path());
    eprintln!("REVIEW_D1 result: {:?}", result.as_ref().map(|e| &e.final_state).map_err(|e| format!("{e:#}")));
    eprintln!("REVIEW_D1 files after: {left:?}");
    assert!(result.is_ok(), "a routed job was thrown away: {:#}", result.unwrap_err());
    // Review-fixes 2c: the earlier log is kept, this run's log has its own
    // name, the session is written and no temporary SES is left.
    assert_eq!(std::fs::read_to_string(temp.path().join("board.freerouting.log")).unwrap(), "log of an earlier run that timed out");
    assert!(result.as_ref().unwrap().diagnostics_path.as_deref().is_some_and(|p| p.ends_with("board.freerouting-2.log")));
    assert!(ses.is_file());
    assert!(!left.iter().any(|n| n.ends_with(".tmp.ses")), "{left:?}");
}

/// D2: on an error, the whole Freerouting stderr goes into the error text the
/// tool returns. The eth board's job with a 25 s overall timeout.
#[tokio::test]
#[ignore = "review D: needs java, the jar and the eth job DSN"]
async fn review_d_an_error_carries_the_whole_freerouting_stderr() {
    let src = std::env::var("REVIEW_D_DSN").expect("set REVIEW_D_DSN to a scratch copy of a large job DSN (eth_board route/all/job.dsn)");
    let temp = tempfile::tempdir().unwrap();
    let dsn = temp.path().join("job.dsn");
    std::fs::copy(&src, &dsn).unwrap();
    let ses = temp.path().join("job.ses");
    let mut settings = quick(Duration::from_secs(25));
    settings.max_passes = Some(100);
    // Review-fixes 2c: a job timeout must be under the overall timeout (D9);
    // none here, so the overall timeout is what ends the run.
    settings.job_timeout_seconds = None;
    let error = route_local(Path::new(JAR), &dsn, &ses, &settings).await.unwrap_err();
    let text = format!("Freerouting MCP routing failed: {error:#}");
    let log = std::fs::metadata(temp.path().join("job.freerouting.log")).map(|m| m.len()).unwrap_or(0);
    eprintln!("REVIEW_D2 error text {} bytes; diagnostics log {} bytes; head: {}", text.len(), log, text.chars().take(160).collect::<String>());
    assert!(text.len() < 16 * 1024, "the tool error is {} bytes", text.len());
    assert!(text.starts_with("Freerouting MCP routing failed: Freerouting MCP job exceeded the overall timeout"), "{}", &text[..text.len().min(300)]);
    assert!(text.contains("job.freerouting.log"));
    let left = names(temp.path());
    assert!(!left.iter().any(|n| n.ends_with(".tmp.ses")), "{left:?}");
}
