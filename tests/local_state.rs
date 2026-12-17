//! Integration tests proving Slice 1A.2 multi-process concurrency, locking,
//! orphan-sweep, and manifest invariants for `FileLocalStore` and `quota`.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use secondchair::clock::Clock;
use secondchair::config::UserConfig;
use secondchair::local::state::{
    BucketCandidate, CooldownReason, CooldownSpec, FileLocalStore, LocalState,
    ReservationSettlement, ResetOptions, SkipReason,
};
use secondchair::quota::QuotaLimits;
use secondchair::types::{BucketId, CooldownKind, ResetDay};
use tempfile::tempdir;

const WORKER_ENV: &str = "SECONDCHAIR_TEST_WORKER";
const STATE_PATH_ENV: &str = "SECONDCHAIR_TEST_STATE_PATH";
const READY_PATH_ENV: &str = "SECONDCHAIR_TEST_READY_PATH";
const GO_PATH_ENV: &str = "SECONDCHAIR_TEST_GO_PATH";
const DONE_PATH_ENV: &str = "SECONDCHAIR_TEST_DONE_PATH";
const RELEASE_PATH_ENV: &str = "SECONDCHAIR_TEST_RELEASE_PATH";
const CAP_ENV: &str = "SECONDCHAIR_TEST_CAP";
const NOW_SECS_ENV: &str = "SECONDCHAIR_TEST_NOW_SECS";

#[derive(Clone)]
struct FixedClock(Arc<Mutex<DateTime<Utc>>>);

impl FixedClock {
    fn new(ts: DateTime<Utc>) -> Self {
        Self(Arc::new(Mutex::new(ts)))
    }

    fn set(&self, ts: DateTime<Utc>) {
        *self.0.lock().expect("clock mutex not poisoned") = ts;
    }
}

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().expect("clock mutex not poisoned")
    }
}

fn utc(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
}

fn nz(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap()
}

fn bucket(name: &str) -> BucketId {
    BucketId::try_from(name).unwrap()
}

fn write_file_atomic(path: &Path, bytes: &[u8]) {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).unwrap();
    fs::rename(&tmp, path).unwrap();
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for barrier file {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn spawn_worker(mode: &str, envs: &[(&str, &str)]) -> Command {
    let exe = std::env::current_exe().expect("resolve current test binary");
    let mut cmd = Command::new(exe);
    cmd.args([
        "--ignored",
        "--exact",
        "multi_process_worker",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(WORKER_ENV, mode)
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd
}

/// Child-process entrypoint executed by the multi-process integration tests
/// below. Kept ignored so normal `cargo test` invocations skip it directly.
#[test]
#[ignore = "invoked as a child process by local_state integration tests"]
fn multi_process_worker() {
    let Ok(mode) = std::env::var(WORKER_ENV) else {
        return;
    };

    match mode.as_str() {
        "exit_immediately" => {}
        "reserve" => {
            let state_path = PathBuf::from(std::env::var(STATE_PATH_ENV).unwrap());
            let ready_path = PathBuf::from(std::env::var(READY_PATH_ENV).unwrap());
            let go_path = PathBuf::from(std::env::var(GO_PATH_ENV).unwrap());
            let done_path = PathBuf::from(std::env::var(DONE_PATH_ENV).unwrap());
            let release_path = PathBuf::from(std::env::var(RELEASE_PATH_ENV).unwrap());
            let cap: u32 = std::env::var(CAP_ENV).unwrap().parse().unwrap();
            let now_secs: i64 = std::env::var(NOW_SECS_ENV).unwrap().parse().unwrap();
            let now = DateTime::from_timestamp(now_secs, 0).unwrap();

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let store = FileLocalStore::with_clock(state_path, Arc::new(FixedClock::new(now)));
            let cand = BucketCandidate::new(
                bucket("shared"),
                QuotaLimits {
                    hourly_cap: Some(nz(cap)),
                    ..QuotaLimits::default()
                },
            );

            fs::write(&ready_path, b"ready").unwrap();
            wait_for_file(&go_path, Duration::from_secs(10));

            let outcome = rt
                .block_on(store.reserve(vec![cand], Duration::from_secs(300)))
                .unwrap();
            let payload = match outcome.reserved {
                Some((_, res)) => format!("RESERVED:{}", res.id),
                None => format!("SKIPPED:{:?}", outcome.skipped),
            };
            write_file_atomic(&done_path, payload.as_bytes());
            // Stay alive until the parent verifies active reservations so a fast
            // winner cannot exit and trigger a legitimate dead-PID orphan sweep.
            wait_for_file(&release_path, Duration::from_secs(10));
        }
        "hold_and_sleep" => {
            let state_path = PathBuf::from(std::env::var(STATE_PATH_ENV).unwrap());
            let ready_path = PathBuf::from(std::env::var(READY_PATH_ENV).unwrap());
            let go_path = PathBuf::from(std::env::var(GO_PATH_ENV).unwrap());
            let done_path = PathBuf::from(std::env::var(DONE_PATH_ENV).unwrap());
            let now_secs: i64 = std::env::var(NOW_SECS_ENV).unwrap().parse().unwrap();
            let now = DateTime::from_timestamp(now_secs, 0).unwrap();

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let store = FileLocalStore::with_clock(state_path, Arc::new(FixedClock::new(now)));
            let cand = BucketCandidate::new(
                bucket("primary"),
                QuotaLimits {
                    hourly_cap: Some(nz(1)),
                    ..QuotaLimits::default()
                },
            );

            let outcome = rt
                .block_on(store.reserve(vec![cand], Duration::from_secs(300)))
                .unwrap();
            let (_, res) = outcome.reserved.expect("holder must reserve primary");

            // Signal parent that the reservation is active and the "run" is in flight.
            write_file_atomic(&ready_path, res.id.as_bytes());
            wait_for_file(&go_path, Duration::from_secs(10));

            let settled = rt
                .block_on(store.settle(res.id, ReservationSettlement::Keep { succeeded: true }))
                .unwrap();
            assert!(settled, "holder must settle its own reservation");
            fs::write(&done_path, b"done").unwrap();
        }
        other => panic!("unknown worker mode: {other}"),
    }
}

#[tokio::test]
async fn concurrent_os_processes_with_remaining_quota_one_never_exceed_cap() {
    let dir = tempdir().unwrap();
    let state_path = dir.path().join("local-state.json");
    let now = utc(2026, 12, 17, 12, 0, 0);
    let clock = Arc::new(FixedClock::new(now));
    let store = FileLocalStore::with_clock(&state_path, clock);

    // Seed 2 already-used dispatches against an hourly cap of 3 (remaining quota = 1).
    let cap = 3u32;
    let seed_cand = BucketCandidate::new(
        bucket("shared"),
        QuotaLimits {
            hourly_cap: Some(nz(cap)),
            ..QuotaLimits::default()
        },
    )
    .with_pid(None);
    for _ in 0..2 {
        let out = store
            .reserve(vec![seed_cand.clone()], Duration::from_secs(300))
            .await
            .unwrap();
        let (_, res) = out.reserved.unwrap();
        assert!(
            store
                .settle(res.id, ReservationSettlement::Keep { succeeded: true })
                .await
                .unwrap()
        );
    }

    let go_path = dir.path().join("go");
    let release_path = dir.path().join("release");
    let state_str = state_path.to_str().unwrap();
    let go_str = go_path.to_str().unwrap();
    let release_str = release_path.to_str().unwrap();
    let cap_str = cap.to_string();
    let now_str = now.timestamp().to_string();

    struct ReleaseOnDrop(PathBuf);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let _ = fs::write(&self.0, b"release");
        }
    }
    let _release_guard = ReleaseOnDrop(release_path.clone());

    let worker_count = 4usize;
    let mut ready_paths = Vec::with_capacity(worker_count);
    let mut done_paths = Vec::with_capacity(worker_count);
    let mut children = Vec::with_capacity(worker_count);

    for i in 0..worker_count {
        let ready = dir.path().join(format!("ready-{i}"));
        let done = dir.path().join(format!("done-{i}"));
        let ready_str = ready.to_str().unwrap().to_owned();
        let done_str = done.to_str().unwrap().to_owned();
        let child = spawn_worker(
            "reserve",
            &[
                (STATE_PATH_ENV, state_str),
                (READY_PATH_ENV, &ready_str),
                (GO_PATH_ENV, go_str),
                (DONE_PATH_ENV, &done_str),
                (RELEASE_PATH_ENV, release_str),
                (CAP_ENV, &cap_str),
                (NOW_SECS_ENV, &now_str),
            ],
        )
        .spawn()
        .unwrap();
        ready_paths.push(ready);
        done_paths.push(done);
        children.push(child);
    }

    for ready in &ready_paths {
        wait_for_file(ready, Duration::from_secs(10));
    }
    fs::write(&go_path, b"go").unwrap();

    // Wait for every worker to finish reserving while all workers remain alive.
    let mut reserved_ids = BTreeSet::new();
    let mut skipped_count = 0usize;
    for done in &done_paths {
        wait_for_file(done, Duration::from_secs(10));
        let payload = fs::read_to_string(done).unwrap();
        if let Some(id) = payload.strip_prefix("RESERVED:") {
            reserved_ids.insert(id.to_owned());
        } else if payload.starts_with("SKIPPED:") {
            skipped_count += 1;
        } else {
            panic!("unexpected outcome payload: {payload:?}");
        }
    }

    assert_eq!(reserved_ids.len(), 1, "exactly one worker may reserve");
    assert_eq!(skipped_count, worker_count - 1);

    let winner_id = reserved_ids.iter().next().unwrap();
    let final_state = store.load().await.unwrap();
    assert_eq!(final_state.buckets["shared"].dispatch_timestamps.len(), 3);
    assert_eq!(final_state.active_reservations.len(), 1);
    assert!(final_state.active_reservations.contains_key(winner_id));

    fs::write(&release_path, b"release").unwrap();
    for child in children {
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "worker failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
}

#[tokio::test]
async fn lock_is_not_held_while_reserved_process_is_sleeping() {
    let dir = tempdir().unwrap();
    let state_path = dir.path().join("local-state.json");
    let ready_path = dir.path().join("ready");
    let go_path = dir.path().join("go");
    let done_path = dir.path().join("done");
    let now = utc(2026, 12, 17, 12, 0, 0);
    let now_str = now.timestamp().to_string();

    let mut holder = spawn_worker(
        "hold_and_sleep",
        &[
            (STATE_PATH_ENV, state_path.to_str().unwrap()),
            (READY_PATH_ENV, ready_path.to_str().unwrap()),
            (GO_PATH_ENV, go_path.to_str().unwrap()),
            (DONE_PATH_ENV, done_path.to_str().unwrap()),
            (NOW_SECS_ENV, &now_str),
        ],
    )
    .spawn()
    .unwrap();

    wait_for_file(&ready_path, Duration::from_secs(10));
    let holder_res_id = fs::read_to_string(&ready_path).unwrap();

    let store = FileLocalStore::with_clock(&state_path, Arc::new(FixedClock::new(now)));

    // 1. Direct non-blocking try_lock must succeed immediately while holder is waiting.
    let probe_lock = File::options()
        .read(true)
        .write(true)
        .open(store.lock_path())
        .unwrap();
    probe_lock
        .try_lock()
        .expect("sidecar lock must NOT be held while reserved run is sleeping");
    probe_lock.unlock().unwrap();

    // 2. Another reservation on a secondary bucket (falling back past exhausted primary)
    //    succeeds without waiting for the holder to finish, and does NOT sweep the live PID.
    let outcome = store
        .reserve(
            vec![
                BucketCandidate::new(
                    bucket("primary"),
                    QuotaLimits {
                        hourly_cap: Some(nz(1)),
                        ..QuotaLimits::default()
                    },
                ),
                BucketCandidate::new(
                    bucket("secondary"),
                    QuotaLimits {
                        hourly_cap: Some(nz(1)),
                        ..QuotaLimits::default()
                    },
                ),
            ],
            Duration::from_secs(300),
        )
        .await
        .unwrap();
    assert!(
        outcome.swept_orphans.is_empty(),
        "live PID must not be swept"
    );
    assert_eq!(outcome.skipped.len(), 1);
    assert!(matches!(
        outcome.skipped[0].2,
        SkipReason::HourlyCapExceeded { .. }
    ));
    let (idx, sec_res) = outcome.reserved.unwrap();
    assert_eq!(idx, 1);
    assert_eq!(sec_res.bucket, bucket("secondary"));

    // Both reservations are active concurrently.
    let mid = store.load().await.unwrap();
    assert!(mid.active_reservations.contains_key(&holder_res_id));
    assert!(mid.active_reservations.contains_key(&sec_res.id));

    // Settle secondary as released (e.g. review_skipped), then release holder to finish.
    assert!(
        store
            .settle(
                sec_res.id,
                ReservationSettlement::Release { cooldown: None },
            )
            .await
            .unwrap()
    );

    fs::write(&go_path, b"go").unwrap();
    wait_for_file(&done_path, Duration::from_secs(10));
    assert!(holder.wait().unwrap().success());

    let after = store.load().await.unwrap();
    assert!(after.active_reservations.is_empty());
    assert_eq!(after.buckets["primary"].dispatch_timestamps.len(), 1);
    assert_eq!(after.buckets["secondary"].dispatch_timestamps.len(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn dead_pid_orphan_reservation_is_swept_conservatively() {
    let dir = tempdir().unwrap();
    let state_path = dir.path().join("local-state.json");
    let now = utc(2026, 12, 17, 12, 0, 0);
    let clock = Arc::new(FixedClock::new(now));
    let store = FileLocalStore::with_clock(&state_path, clock);

    // Spawn and reap a real short-lived child so its PID yields ESRCH on kill(pid, 0).
    let mut dead_child = spawn_worker("exit_immediately", &[]).spawn().unwrap();
    let dead_pid = dead_child.id();
    assert!(dead_child.wait().unwrap().success());

    let limits = QuotaLimits {
        hourly_cap: Some(nz(1)),
        monthly_cap: Some(nz(5)),
        reset_day: ResetDay::new(1).unwrap(),
        credits_per_dispatch: nz(2),
        ..QuotaLimits::default()
    };
    let out = store
        .reserve(
            vec![BucketCandidate::new(bucket("b"), limits).with_pid(Some(dead_pid))],
            Duration::from_secs(900),
        )
        .await
        .unwrap();
    let (_, dead_res) = out.reserved.unwrap();

    // Even with 0 seconds elapsed (well within max_timeout * 2), the dead PID is swept.
    let out2 = store
        .reserve(
            vec![BucketCandidate::new(bucket("b"), limits)],
            Duration::from_secs(900),
        )
        .await
        .unwrap();
    assert_eq!(out2.swept_orphans.len(), 1);
    assert_eq!(out2.swept_orphans[0].id, dead_res.id);
    // Debit was retained conservatively, so hourly_cap = 1 still blocks the next reserve.
    assert!(out2.reserved.is_none());
    assert!(matches!(
        out2.skipped[0].2,
        SkipReason::HourlyCapExceeded { .. }
    ));

    let state = store.load().await.unwrap();
    assert!(state.active_reservations.is_empty());
    assert_eq!(state.buckets["b"].dispatch_timestamps, vec![now]);
    assert_eq!(state.buckets["b"].monthly_count, 2);

    // Late settle from the swept reservation is a no-op.
    assert!(
        !store
            .settle(
                dead_res.id,
                ReservationSettlement::Release { cooldown: None },
            )
            .await
            .unwrap()
    );
    assert_eq!(store.load().await.unwrap().buckets["b"].monthly_count, 2);
}

#[tokio::test]
async fn file_store_profile_reservation_reset_and_monthly_rollover() {
    let user = UserConfig::from_toml_str(
        r#"
schema_version = 1
default_order = ["cr"]

[profiles.cr]
kind = "coderabbit-cli"
bucket = "cr-bucket"
hourly_cap = 2
monthly_cap = 4
reset_day = 28
credits_per_dispatch = 2
argv = ["coderabbit", "review", "--agent"]
"#,
    )
    .unwrap();
    let profile = &user.profiles["cr"];
    let cand = BucketCandidate::from_profile(profile).with_pid(None);

    let dir = tempdir().unwrap();
    let state_path = dir.path().join("secondchair").join("local-state.json");
    let clock = Arc::new(FixedClock::new(utc(2024, 2, 27, 23, 0, 0)));
    let store = FileLocalStore::with_clock(&state_path, clock.clone());

    let r1 = store
        .reserve(vec![cand.clone()], Duration::from_secs(60))
        .await
        .unwrap()
        .reserved
        .unwrap()
        .1;
    let r2 = store
        .reserve(vec![cand.clone()], Duration::from_secs(60))
        .await
        .unwrap()
        .reserved
        .unwrap()
        .1;
    assert_eq!(r1.window_start, Some(utc(2024, 1, 28, 0, 0, 0)));
    assert_eq!(r1.credits, 2);
    assert_ne!(r1.id, r2.id);

    // Release r1 with a rate-limit cooldown, then reset that bucket's cooldown.
    let cooldown_until = utc(2024, 2, 27, 23, 30, 0);
    assert!(
        store
            .settle(
                r1.id.clone(),
                ReservationSettlement::Release {
                    cooldown: Some(CooldownSpec {
                        until: cooldown_until,
                        kind: CooldownKind::RateLimit,
                        reason: Some(CooldownReason::RateLimited),
                    }),
                },
            )
            .await
            .unwrap()
    );
    // Double settle returns false.
    assert!(
        !store
            .settle(r1.id, ReservationSettlement::Release { cooldown: None })
            .await
            .unwrap()
    );

    let summary = store
        .reset(ResetOptions {
            bucket: Some(bucket("cr-bucket")),
            clear_reservations: false,
        })
        .await
        .unwrap();
    assert!(summary.changed());
    assert!(summary.cleared_cooldowns.contains(&bucket("cr-bucket")));

    // Advance past ResetDay(28) boundary into leap-year Feb 28: monthly count rolls over.
    clock.set(utc(2024, 2, 28, 0, 0, 0));
    let r3 = store
        .reserve(vec![cand], Duration::from_secs(60))
        .await
        .unwrap()
        .reserved
        .unwrap()
        .1;
    assert_eq!(r3.window_start, Some(utc(2024, 2, 28, 0, 0, 0)));
    assert_eq!(
        store.load().await.unwrap().buckets["cr-bucket"].monthly_count,
        2
    );

    // r2 exceeded its 900s profile timeout * 2 (3600s > 1800s), so the rollover reserve swept it conservatively.
    let state = store.load().await.unwrap();
    assert!(!state.active_reservations.contains_key(&r2.id));
    assert!(state.active_reservations.contains_key(&r3.id));
    assert_eq!(state.buckets["cr-bucket"].monthly_count, 2);

    // Cross-window release via LocalState when r2 is still active leaves new window untouched.
    let mut manual = LocalState::empty(utc(2024, 2, 27, 23, 59, 0));
    let c_long = BucketCandidate::from_profile(profile).with_pid(None);
    let old_res = manual
        .reserve(
            std::slice::from_ref(&c_long),
            utc(2024, 2, 27, 23, 59, 0),
            Duration::from_secs(3600),
        )
        .0
        .reserved
        .unwrap()
        .1;
    let _new_res = manual
        .reserve(
            &[c_long],
            utc(2024, 2, 28, 0, 1, 0),
            Duration::from_secs(3600),
        )
        .0
        .reserved
        .unwrap()
        .1;
    assert_eq!(manual.buckets["cr-bucket"].monthly_count, 2);
    assert!(manual.settle(
        &old_res.id,
        &ReservationSettlement::Release { cooldown: None },
        utc(2024, 2, 28, 0, 2, 0),
    ));
    assert_eq!(manual.buckets["cr-bucket"].monthly_count, 2);

    // A shorter-timeout (60s) caller at +121s must NOT sweep r3 (900s profile timeout -> +1800s).
    clock.set(utc(2024, 2, 28, 0, 0, 0) + TimeDelta::seconds(121));
    let before_expiry = store
        .reserve(vec![], Duration::from_secs(60))
        .await
        .unwrap();
    assert!(before_expiry.swept_orphans.is_empty());
    assert!(
        store
            .load()
            .await
            .unwrap()
            .active_reservations
            .contains_key(&r3.id)
    );

    // At +1801s, r3 exceeds its persisted expires_at and is swept conservatively.
    clock.set(utc(2024, 2, 28, 0, 0, 0) + TimeDelta::seconds(1801));
    let after_sweep = store
        .reserve(vec![], Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(after_sweep.swept_orphans.len(), 1);
    assert_eq!(after_sweep.swept_orphans[0].id, r3.id);
    assert!(store.load().await.unwrap().active_reservations.is_empty());
    assert_eq!(
        store.load().await.unwrap().buckets["cr-bucket"].monthly_count,
        2
    );
}

#[test]
fn m1a_manifest_keeps_serde_json_without_preserve_order_and_excludes_reqwest() {
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let manifest: toml::Value =
        toml::from_str(&fs::read_to_string(manifest_path).unwrap()).unwrap();

    let check_table = |table: &toml::map::Map<String, toml::Value>| {
        assert!(!table.contains_key("reqwest"));
        if let Some(serde_json) = table.get("serde_json").and_then(toml::Value::as_table)
            && let Some(features) = serde_json.get("features").and_then(toml::Value::as_array)
        {
            assert!(
                !features
                    .iter()
                    .any(|f| f.as_str() == Some("preserve_order")),
                "serde_json must not enable `preserve_order`"
            );
        }
    };

    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(table) = manifest.get(section).and_then(toml::Value::as_table) {
            check_table(table);
        }
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for target_cfg in targets.values().filter_map(toml::Value::as_table) {
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(table) = target_cfg.get(section).and_then(toml::Value::as_table) {
                    check_table(table);
                }
            }
        }
    }
}
