//! Small, deterministic invariants run in the ordinary suite. The opt-in
//! study below isolates timing and RSS observations from those assertions.
mod common;
#[path = "../scripts/architecture-runtime/schedule.rs"]
mod schedule;

#[tokio::test]
async fn ordered_wave_retains_the_same_prefix_after_an_early_failure() {
    for pattern in ["tight", "all"] {
        let full = schedule::trial("full", pattern, 4, 9).await;
        let cut = schedule::trial("cutoff", pattern, 4, 9).await;
        assert_eq!(full["output_sha256"], cut["output_sha256"]);
        if pattern == "tight" {
            assert!(cut["launched"].as_u64().unwrap() < 9);
        }
    }
}

#[tokio::test]
async fn origin_queues_retain_input_identity_for_skewed_and_mixed_lists() {
    for pattern in ["grouped", "alternating"] {
        let batch = schedule::trial("batch", pattern, 4, 8).await;
        let ready = schedule::trial("ready", pattern, 4, 8).await;
        assert_eq!(batch["output_sha256"], ready["output_sha256"]);
    }
}

#[path = "../scripts/architecture-runtime/controls.rs"]
mod controls;
#[path = "../scripts/architecture-runtime/grouped_read.rs"]
mod grouped_read;
#[path = "../scripts/architecture-runtime/html_capture.rs"]
mod html_capture;
#[path = "../scripts/architecture-runtime/pdf_capture.rs"]
mod pdf_capture;
#[path = "../scripts/architecture-runtime/replies.rs"]
mod replies;

#[tokio::test]
async fn saved_pdf_captures_use_one_worker_for_a_display_cap() {
    for (view, starts) in [
        ("uncapped", 1),
        ("capped", 1),
        ("fits", 1),
        ("text", 2),
        ("full", 2),
        ("hidden", 2),
        ("find", 2),
    ] {
        let result = pdf_capture::trial(view, 2, true).await;
        assert_eq!(result["worker_starts"], starts, "{view}");
    }
}

#[test]
fn raw_receivers_publish_only_complete_checked_frames() {
    replies::check_failures();
    let size = 256 * 1024 + 1;
    let all = replies::trial(true, size, size);
    let stream = replies::trial(false, size, size);
    assert_eq!(all["output_sha256"], stream["output_sha256"]);
}

#[tokio::test]
async fn a_local_control_cannot_stand_in_for_public_egress() {
    controls::rust_public_only().await;
}

#[test]
#[ignore = "opt-in paired runtime comparisons, see docs/75-runtime-studies.md"]
fn controlled_runtime_matrix() {
    let state = common::TempStateDir::new();
    let mut collector = std::process::Command::new("python3");
    collector.env_clear();
    for key in [
        "PATH",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "RUNTIME_STUDY_TRIALS",
        "RUNTIME_STUDY_LARGE",
        "RUNTIME_STUDY_OUTPUT",
    ] {
        if let Some(value) = std::env::var_os(key) {
            collector.env(key, value);
        }
    }
    assert!(collector
        .arg("-I")
        .arg("scripts/architecture-runtime/study.py")
        .arg(std::env::current_exe().unwrap())
        .env("PLEB_HOME", state.path())
        .env("HOME", state.path())
        .env("PLEB_NO_HOME_CEF", "1")
        .env("PLEB_NO_KEYCHAIN", "1")
        .status()
        .unwrap()
        .success());
}

fn peak_rss_kib() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage writes this entire structure on success.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: the call directly above succeeded.
    let peak = u64::try_from(unsafe { usage.assume_init() }.ru_maxrss).ok()?;
    Some(if cfg!(target_os = "macos") {
        peak / 1024
    } else {
        peak
    })
}

// Invoked by the collector as a fresh test process, one measurement per lifetime.
#[tokio::test]
#[ignore = "internal measurement arm"]
async fn runtime_study_arm() {
    let Ok(input) = std::env::var("RUNTIME_STUDY_ARM") else {
        return;
    };
    let (mode, pattern, width, count): (String, String, usize, usize) =
        serde_json::from_str(&input).unwrap();
    assert!(width <= 16 && count <= 256);
    let mut value = match mode.as_str() {
        "grouped_read" => grouped_read::trial(&pattern, count).await,
        "html_capture" => html_capture::trial(&pattern, count).await,
        "pdf_capture" => pdf_capture::trial(&pattern, count, width == 1).await,
        "production_crawl" => schedule::production_crawl().await,
        "production_daemon" => replies::production_daemon(1024 * 1024).await,
        "renderer_lifecycle" => controls::renderer_lifecycle().await,
        "rust_public_only" => controls::rust_public_only().await,
        "frame_faults" => {
            replies::check_failures();
            serde_json::json!({"truncated_rejected":6,"oversized_rejected":2,"empty_accepted":2})
        }
        "buffered" | "stream" => {
            assert!((1..=32).contains(&count));
            let size = count * 1024 * 1024;
            replies::trial(mode == "buffered", size, size)
        }
        _ => schedule::trial(&mode, &pattern, width, count).await,
    };
    value["rss_kib"] = serde_json::json!(peak_rss_kib());
    println!("W5_RESULT={value}");
}
