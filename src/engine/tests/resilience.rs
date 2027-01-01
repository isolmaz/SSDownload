//! What becomes of downloads, recordings and files when nobody watches: closed windows, failed
//! saves, exits, source refreshes and left-over files.

use super::*;
use crate::test_http::{Config, RetryAfter, Scripted, Server, TempDir};
use std::time::SystemTime;

/// Several scheduler passes (one every 150 ms).
const SETTLE: Duration = Duration::from_millis(600);

fn open(root: &TempDir) -> Engine {
    Engine::open(AppPaths::new(root.0.clone()).unwrap()).unwrap()
}

fn add(engine: &Engine, server: &FileServer, path: &str, root: &TempDir) -> String {
    engine
        .add(file_request(server.url(path), &root.0.join("out")))
        .unwrap()
        .remove(0)
}

fn hits(server: &FileServer, path: &str) -> usize {
    let hits = server.hits.lock().unwrap();
    hits.iter().filter(|hit| *hit == path).count()
}

fn wait_for_hits(server: &FileServer, path: &str, count: usize) {
    wait_until("the server to be asked", || hits(server, path) >= count);
}

fn wait_for_state(engine: &Engine, id: &str, state: JobState) {
    wait_until("the state of the job", || job_state(engine, id) == state);
}

/// Sets daily working hours that open in two hours, for one hour.
fn close_the_daily_window(engine: &Engine) {
    let start = Local::now() + chrono::Duration::hours(2);
    let mut settings = engine.snapshot().settings;
    settings.schedule_enabled = true;
    settings.schedule_start = start.format("%H:%M").to_string();
    settings.schedule_end = (start + chrono::Duration::hours(1))
        .format("%H:%M")
        .to_string();
    engine.update_settings(settings).unwrap();
}

/// The jobs table taken away, so that no job can be saved until `restore`.
struct BrokenQueue(rusqlite::Connection);

impl BrokenQueue {
    const ERROR: &'static str = "no such table: jobs";

    fn new(root: &TempDir) -> Self {
        let paths = AppPaths::new(root.0.clone()).unwrap();
        let connection = rusqlite::Connection::open(paths.database).unwrap();
        connection
            .execute("ALTER TABLE jobs RENAME TO jobs_aside", [])
            .unwrap();
        Self(connection)
    }

    fn is_reported(engine: &Engine) -> bool {
        engine
            .snapshot()
            .warning
            .is_some_and(|warning| warning.contains(Self::ERROR))
    }

    fn restore(self) {
        self.0
            .execute("ALTER TABLE jobs_aside RENAME TO jobs", [])
            .unwrap();
    }
}

#[test]
fn a_running_live_recording_outlives_its_windows_its_quota_and_a_lower_limit() {
    for limit in [
        "daily window",
        "switched off queue",
        "quota",
        "concurrent jobs",
    ] {
        let root = TempDir::new("live-limits");
        let server = FileServer::start(vec![
            ("/live.bin".into(), vec![1; 4096], true),
            ("/other.bin".into(), vec![2; 4096], true),
        ]);
        let engine = open(&root);
        let queue = QueuePolicy {
            quota: Some(QueueQuota {
                limit_bytes: 1000,
                ..Default::default()
            }),
            ..engine.snapshot().settings.queues[0].clone()
        };
        let closed = QueuePolicy {
            enabled: false,
            ..queue.clone()
        };
        engine.update_queue_policy(closed.clone()).unwrap();
        let other = add(&engine, &server, "/other.bin", &root);
        let live = add(&engine, &server, "/live.bin", &root);
        mark_as_live_recording(&live);
        engine.update_queue_policy(queue).unwrap();
        wait_for_hits(&server, "/other.bin", 1);
        wait_for_hits(&server, "/live.bin", 1);

        match limit {
            "daily window" => close_the_daily_window(&engine),
            "switched off queue" => engine.update_queue_policy(closed).unwrap(),
            "quota" => report_downloaded(&engine, &live, &[2_000]),
            _ => {
                let mut settings = engine.snapshot().settings;
                settings.max_active = 1;
                engine.update_settings(settings).unwrap();
            }
        }
        wait_until("the limit to stop the other download", || {
            !job_state(&engine, &other).is_active()
        });
        thread::sleep(SETTLE);
        assert!(job_state(&engine, &live).is_active(), "{limit}");
        assert_eq!(hits(&server, "/live.bin"), 1, "{limit}");

        server.release();
        wait_for_state(&engine, &live, JobState::Completed);
        engine.shutdown();
    }
}

#[test]
fn a_running_live_recording_outlives_a_failed_save_of_the_queue() {
    let root = TempDir::new("live-save");
    let server = FileServer::start(vec![
        ("/live.bin".into(), vec![1; 4096], true),
        ("/other.bin".into(), vec![2; 4096], true),
    ]);
    let engine = open(&root);
    let queue = engine.snapshot().settings.queues[0].clone();
    engine
        .update_queue_policy(QueuePolicy {
            enabled: false,
            ..queue.clone()
        })
        .unwrap();
    let other = add(&engine, &server, "/other.bin", &root);
    let live = add(&engine, &server, "/live.bin", &root);
    mark_as_live_recording(&live);
    engine.update_queue_policy(queue).unwrap();
    wait_for_hits(&server, "/other.bin", 1);
    wait_for_hits(&server, "/live.bin", 1);

    let broken = BrokenQueue::new(&root);
    wait_until("the failed save", || {
        report_downloaded(&engine, &other, &[1_000]);
        BrokenQueue::is_reported(&engine)
    });
    wait_until("the other download to stop", || {
        !job_state(&engine, &other).is_active()
    });
    thread::sleep(SETTLE);
    let recording = job_state(&engine, &live);
    broken.restore();
    server.release();
    wait_for_state(&engine, &live, JobState::Completed);
    engine.shutdown();
    assert!(recording.is_active(), "{recording:?}");
    assert_eq!(hits(&server, "/live.bin"), 1);
}

#[test]
fn closing_the_app_keeps_a_live_recording_that_can_be_ended_in_time() {
    let root = TempDir::new("live-exit");
    let server = FileServer::start(vec![("/live.bin".into(), vec![7; 4096], true)]);
    let engine = open(&root);
    let id = engine
        .add(AddRequest {
            start_at: Some(Utc::now().timestamp() + 3600),
            ..file_request(server.url("/live.bin"), &root.0.join("out"))
        })
        .unwrap()
        .remove(0);
    mark_as_live_recording(&id);
    engine.start_now(&id).unwrap();
    wait_for_hits(&server, "/live.bin", 1);

    // The recording takes a moment to end after the app was told to close.
    let release = server.release.clone();
    let ending = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        release.store(true, Ordering::Release);
    });
    engine.shutdown();
    ending.join().unwrap();

    let paths = AppPaths::new(root.0.clone()).unwrap();
    let stored = stored_job(&paths, &id);
    assert_eq!(stored.state, JobState::Completed, "{}", stored.phase);
    assert_eq!(fs::read(&stored.path).unwrap(), vec![7; 4096]);
}

#[test]
fn downloads_stopped_by_a_failed_save_say_why_and_run_again_once_the_queue_can_be_saved() {
    let root = TempDir::new("save-stop");
    let server = FileServer::start(vec![("/held.bin".into(), vec![3; 4096], true)]);
    let engine = open(&root);
    let id = add(&engine, &server, "/held.bin", &root);
    wait_for_hits(&server, "/held.bin", 1);

    let broken = BrokenQueue::new(&root);
    wait_until("the failed save", || {
        report_downloaded(&engine, &id, &[1_000]);
        BrokenQueue::is_reported(&engine)
    });
    wait_until("the download to stop", || {
        !job_state(&engine, &id).is_active()
    });
    let stopped = job_of(&engine, &id);
    broken.restore();
    wait_for_hits(&server, "/held.bin", 2);
    server.release();
    wait_for_state(&engine, &id, JobState::Completed);
    engine.shutdown();
    assert!(
        stopped.phase.contains(BrokenQueue::ERROR),
        "{}",
        stopped.phase
    );
}

#[test]
fn a_job_that_cannot_be_saved_when_it_starts_waits_and_starts_once_the_queue_can_be_saved() {
    // The first attempt is told to come back, and the queue breaks before the second one starts.
    let server = Server::start(Config {
        size: 4096,
        scripted: vec![Scripted {
            status: 503,
            retry_after: Some(RetryAfter::Seconds(3)),
        }],
        ..Config::default()
    });
    let root = TempDir::new("save-start");
    let engine = open(&root);
    // Only a job that was started by hand runs outside the daily window.
    close_the_daily_window(&engine);
    let id = engine
        .add(file_request(
            server.url("/payload.bin"),
            &root.0.join("out"),
        ))
        .unwrap()
        .remove(0);
    engine.start_now(&id).unwrap();
    wait_until("the first attempt to end", || {
        let job = job_of(&engine, &id);
        job.attempts == 1 && job.state == JobState::Queued
    });

    let broken = BrokenQueue::new(&root);
    wait_until("the failed save", || BrokenQueue::is_reported(&engine));
    let waiting = job_of(&engine, &id);
    assert_eq!(server.log().len(), 1, "the job started before it was saved");
    broken.restore();
    assert_eq!(waiting.state, JobState::Queued, "{:?}", waiting.error);
    assert!(
        waiting.phase.contains(BrokenQueue::ERROR),
        "{}",
        waiting.phase
    );
    wait_for_state(&engine, &id, JobState::Completed);
    engine.shutdown();
}

#[test]
fn a_download_that_ends_while_the_queue_cannot_be_saved_still_ends_its_queue() {
    let root = TempDir::new("save-end");
    let server = FileServer::start(vec![("/held.bin".into(), vec![3; 4096], true)]);
    let engine = open(&root);
    let queue = notify_when_the_default_queue_finishes(&engine);
    let id = add(&engine, &server, "/held.bin", &root);
    wait_for_hits(&server, "/held.bin", 1);

    let broken = BrokenQueue::new(&root);
    server.release();
    wait_until("the failed save", || BrokenQueue::is_reported(&engine));
    broken.restore();
    wait_for_state(&engine, &id, JobState::Completed);
    wait_until("the notice of the finished queue", || {
        notified_finish(&engine, &queue)
    });
    assert_eq!(hits(&server, "/held.bin"), 1);
    engine.shutdown();
}

#[test]
fn start_now_runs_a_job_while_the_daily_window_is_closed() {
    let root = TempDir::new("start-window");
    let server = FileServer::start(vec![("/now.bin".into(), vec![1; 4096], false)]);
    let engine = open(&root);
    close_the_daily_window(&engine);
    let id = add(&engine, &server, "/now.bin", &root);
    assert_eq!(job_state(&engine, &id), JobState::Scheduled);

    engine.start_now(&id).unwrap();
    wait_for_state(&engine, &id, JobState::Completed);
    engine.shutdown();
}

#[test]
fn start_now_runs_a_job_whose_last_run_is_still_being_paused() {
    let root = TempDir::new("start-stopping");
    let server = FileServer::start(vec![("/now.bin".into(), vec![1; 4096], true)]);
    let engine = open(&root);
    let id = add(&engine, &server, "/now.bin", &root);
    wait_for_hits(&server, "/now.bin", 1);

    engine.pause(&id).unwrap();
    engine.start_now(&id).unwrap();
    wait_for_hits(&server, "/now.bin", 2);
    server.release();
    wait_for_state(&engine, &id, JobState::Completed);
    engine.shutdown();
}

#[test]
fn start_now_gives_a_failed_job_its_retries_and_its_queue_the_completion_action_again() {
    let server = Server::start(Config {
        size: 4096,
        // Each attempt asks with a HEAD and then a GET. Two attempts end the first run; the third
        // one, of Start now, fails as well.
        scripted: vec![
            Scripted {
                status: 500,
                retry_after: None,
            };
            2 * 3
        ],
        ..Config::default()
    });
    let root = TempDir::new("start-failed");
    let engine = open(&root);
    let mut settings = engine.snapshot().settings;
    settings.retry_limit = 1;
    engine.update_settings(settings).unwrap();
    let queue = notify_when_the_default_queue_finishes(&engine);
    let id = engine
        .add(file_request(
            server.url("/payload.bin"),
            &root.0.join("out"),
        ))
        .unwrap()
        .remove(0);
    wait_for_state(&engine, &id, JobState::Failed);

    engine.start_now(&id).unwrap();
    wait_until("the second run to end", || {
        job_state(&engine, &id).is_terminal()
    });
    let job = job_of(&engine, &id);
    assert_eq!(job.state, JobState::Completed, "{:?}", job.error);
    wait_until("the notice of the finished queue", || {
        notified_finish(&engine, &queue)
    });
    engine.shutdown();
}

#[test]
fn pause_all_leaves_failed_jobs_failed() {
    let root = TempDir::new("pause-failed");
    let server = FileServer::start(Vec::new());
    let engine = open(&root);
    let id = add(&engine, &server, "/missing.bin", &root);
    wait_for_state(&engine, &id, JobState::Failed);

    engine.pause_all().unwrap();
    assert_eq!(job_state(&engine, &id), JobState::Failed);
    engine.shutdown();
}

#[test]
fn a_source_refresh_keeps_the_queue_and_the_speed_limit_set_while_it_was_open() {
    let root = TempDir::new("refresh-current");
    let engine = open(&root);
    let queue = engine.create_queue("Other".into()).unwrap();
    let id = engine
        .add(AddRequest {
            queue_id: Some(queue.clone()),
            directory: Some(root.0.join("out")),
            ..refresh_request("https://old.example.test/refresh.bin".into())
        })
        .unwrap()
        .remove(0);
    let ticket = engine.begin_source_refresh(&id).unwrap();
    engine.delete_queue(queue).unwrap();
    engine.set_speed_limit(vec![id.clone()], 77).unwrap();

    let mut request = (*ticket.request).clone();
    request.url = "https://new.example.test/refresh.bin".into();
    engine
        .complete_source_refresh(&id, &ticket.token, request, false)
        .unwrap();
    let request = job_of(&engine, &id).request;
    assert_eq!(request.url, "https://new.example.test/refresh.bin");
    assert_eq!(request.queue_id.as_deref(), Some(DEFAULT_QUEUE_ID));
    assert_eq!(request.speed_limit_kib, Some(77));
    // Settings that name every queue of a job can be saved.
    engine.update_settings(engine.snapshot().settings).unwrap();
    engine.shutdown();
}

#[test]
fn a_source_refresh_keeps_the_chosen_items_of_a_playlist() {
    let previous = AddRequest {
        playlist: true,
        playlist_items: Some("2-3".into()),
        ..refresh_request("https://old.example.test/list".into())
    };
    let mut next = AddRequest {
        playlist: true,
        ..refresh_request("https://new.example.test/list".into())
    };
    preserve_refresh_contract(&previous, &mut next);
    assert_eq!(next.playlist_items.as_deref(), Some("2-3"));
}

#[test]
fn a_name_given_while_the_source_is_refreshed_is_the_name_of_the_finished_file() {
    let root = TempDir::new("refresh-name");
    let server = FileServer::start(vec![("/fresh.bin".into(), vec![9; 4096], false)]);
    let engine = open(&root);
    let id = engine
        .add(AddRequest {
            directory: Some(root.0.join("out")),
            ..refresh_request("https://old.example.test/refresh.bin".into())
        })
        .unwrap()
        .remove(0);
    let ticket = engine.begin_source_refresh(&id).unwrap();
    let mut request = (*ticket.request).clone();
    request.url = server.url("/fresh.bin");
    request.filename = Some("renamed.bin".into());
    engine
        .complete_source_refresh(&id, &ticket.token, request, false)
        .unwrap();
    assert_eq!(job_of(&engine, &id).name, "renamed.bin");

    engine.start_now(&id).unwrap();
    wait_for_state(&engine, &id, JobState::Completed);
    let job = job_of(&engine, &id);
    engine.shutdown();
    assert_eq!(job.path, root.0.join("out").join("renamed.bin"));
    assert_eq!(job.name, "renamed.bin");
    let on_disk = fs::read_dir(root.0.join("out"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(on_disk, ["renamed.bin"]);
}

#[test]
fn jobs_with_their_own_speed_limit_stay_inside_the_global_one() {
    const KIB: u64 = 1024;
    let server = Server::start(Config {
        size: 32 * KIB * KIB,
        ..Config::default()
    });
    let root = TempDir::new("speed-share");
    let engine = open(&root);
    let mut settings = engine.snapshot().settings;
    settings.speed_limit_kib = 500;
    settings.connections = 1;
    engine.update_settings(settings).unwrap();
    let downloads = [
        ("/a.bin", Some(500)),
        ("/b.bin", Some(500)),
        ("/c.bin", None),
    ];
    let ids = downloads.map(|(path, speed_limit_kib)| {
        engine
            .add(AddRequest {
                speed_limit_kib,
                ..file_request(server.url(path), &root.0.join("out"))
            })
            .unwrap()
            .remove(0)
    });
    let received = || {
        ids.iter()
            .map(|id| job_of(&engine, id).downloaded)
            .collect::<Vec<_>>()
    };
    wait_until("every download to receive", || {
        received().iter().all(|bytes| *bytes > 0)
    });
    let started = Instant::now();
    let before = received().iter().sum::<u64>();
    thread::sleep(Duration::from_secs(4));
    let bytes = received().iter().sum::<u64>() - before;
    let rate = bytes as f64 / started.elapsed().as_secs_f64() / KIB as f64;
    engine.shutdown();
    // The three limits taken one by one add up to 1500 KiB/s.
    assert!(rate < 1000.0, "{rate:.0} KiB/s under a limit of 500");
}

#[test]
fn a_job_does_not_start_on_the_space_that_running_downloads_still_need() {
    let root = TempDir::new("space-share");
    let server = FileServer::start(vec![
        ("/running.bin".into(), vec![1; 4096], true),
        ("/second.bin".into(), vec![2; 4096], false),
    ]);
    let engine = open(&root);
    let running = add(&engine, &server, "/running.bin", &root);
    wait_for_hits(&server, "/running.bin", 1);
    thread::sleep(SETTLE);
    // The running download has more to come than any disk holds.
    send_to_the_worker(&engine, &|generation| WorkerEvent::Progress {
        id: running.clone(),
        generation,
        value: TransferProgress {
            downloaded: 1_000,
            total: Some(1 << 60),
            ..TransferProgress::default()
        },
    });
    wait_until("the size of the running download", || {
        job_of(&engine, &running).total == Some(1 << 60)
    });

    let second = add(&engine, &server, "/second.bin", &root);
    wait_until("the second job to be judged", || {
        matches!(
            job_state(&engine, &second),
            JobState::Paused | JobState::Completed
        )
    });
    let held = job_of(&engine, &second);
    assert_eq!(held.state, JobState::Paused);
    assert!(held.error.is_some());

    server.release();
    wait_for_state(&engine, &running, JobState::Completed);
    engine.resume(&second).unwrap();
    wait_for_state(&engine, &second, JobState::Completed);
    engine.shutdown();
}

#[test]
fn clearing_a_completed_job_removes_the_files_an_earlier_clean_up_left() {
    let root = TempDir::new("clear-leftovers");
    let server = FileServer::start(vec![("/done.bin".into(), vec![1; 4096], false)]);
    let engine = open(&root);
    let id = add(&engine, &server, "/done.bin", &root);
    wait_for_state(&engine, &id, JobState::Completed);
    let job = job_of(&engine, &id);
    let claim = crate::recovery::claim_path(&job.path);
    fs::write(&claim, &id).unwrap();
    let work = job.work_dir.unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join(".job"), &id).unwrap();
    fs::write(work.join("done.bin.ssdownload.part"), b"left").unwrap();

    engine.clear_completed().unwrap();
    engine.shutdown();
    assert!(!claim.exists());
    assert!(!work.exists());
    assert_eq!(fs::read(&job.path).unwrap(), vec![1; 4096]);
}

#[test]
fn clearing_a_completed_job_leaves_the_name_that_another_job_has_reserved_since() {
    // The answer names the first file, which frees the name its address gave it; the second job
    // has the same address and reserves that name.
    let named = Server::start(Config {
        size: 4096,
        content_disposition: Some("attachment; filename=\"named.bin\"".into()),
        ..Config::default()
    });
    let held = FileServer::start(vec![("/get.php".into(), vec![2; 4096], true)]);
    let root = TempDir::new("clear-reserved");
    let engine = open(&root);
    let first = engine
        .add(file_request(named.url("/get.php"), &root.0.join("out")))
        .unwrap()
        .remove(0);
    wait_for_state(&engine, &first, JobState::Completed);
    let published = job_of(&engine, &first).path;
    assert_eq!(published.file_name().unwrap(), "named.bin");
    let second = add(&engine, &held, "/get.php", &root);
    wait_for_hits(&held, "/get.php", 1);
    let reserved = crate::recovery::claim_path(&job_of(&engine, &second).path);
    assert_eq!(
        reserved,
        crate::recovery::claim_path(&root.0.join("out").join("get.php"))
    );

    engine.clear_completed().unwrap();
    wait_until("the completed job to go", || {
        engine.snapshot().jobs.iter().all(|job| job.id != first)
    });
    assert_eq!(engine.snapshot().warning, None);
    assert_eq!(fs::read_to_string(&reserved).unwrap(), second);
    assert!(published.exists());

    held.release();
    wait_for_state(&engine, &second, JobState::Completed);
    engine.shutdown();
}

#[test]
fn the_space_an_unfinished_file_has_already_is_not_reserved_for_its_download_again() {
    // A volume without sparse files gives the unfinished file all of its size when it is created.
    let root = TempDir::new("space-allocated");
    let size = 8 * 1024 * 1024;
    let (mut job, _) = job_with_a_work_folder(&root.0, "https://example.test/file.bin".into());
    job.total = Some(size);
    job.downloaded = 1_000;
    let beside = root.0.join("out").join("other.bin");
    let reserved = |job: &Job| reserved_by_running_jobs(std::iter::once(job), &beside);
    assert_eq!(reserved(&job), size - 1_000);

    let unfinished = crate::recovery::prepare_work(&job).unwrap();
    fs::File::create(append_path_suffix(&unfinished, ".ssdownload.part"))
        .unwrap()
        .set_len(size)
        .unwrap();
    assert_eq!(reserved(&job), 0);
}

#[test]
fn the_space_of_a_drive_is_shared_by_its_root_and_its_folders() {
    let root = TempDir::new("space-root");
    let (mut job, output) = job_with_a_work_folder(&root.0, "https://example.test/file.bin".into());
    let in_the_root = root.0.ancestors().last().unwrap().join("other.bin");
    assert!(volume_of(&output).is_some());
    assert_eq!(volume_of(&in_the_root), volume_of(&output));

    job.total = Some(1_000);
    let running = std::iter::once(&job);
    assert_eq!(reserved_by_running_jobs(running, &in_the_root), 1_000);
}

/// The mark Windows puts on a file from the internet, if the file has one.
fn internet_mark(path: &Path) -> Option<String> {
    fs::read_to_string(append_path_suffix(path, ":Zone.Identifier")).ok()
}

#[test]
fn a_file_found_finished_when_the_app_starts_is_marked_as_downloaded() {
    let root = TempDir::new("recovered-mark");
    let server = FileServer::start(vec![("/setup.exe".into(), vec![1; 4096], false)]);
    let engine = open(&root);
    let id = add(&engine, &server, "/setup.exe", &root);
    wait_for_state(&engine, &id, JobState::Completed);
    engine.shutdown();

    // The app stopped after it published the file and before it marked and recorded it.
    let paths = AppPaths::new(root.0.clone()).unwrap();
    let mut job = stored_job(&paths, &id);
    job.state = JobState::Downloading;
    Store::open(&paths.database)
        .unwrap()
        .save_job(&job)
        .unwrap();
    fs::write(append_path_suffix(&job.path, ":Zone.Identifier"), b"").unwrap();

    let engine = open(&root);
    assert_eq!(job_state(&engine, &id), JobState::Completed);
    engine.shutdown();
    let mark = internet_mark(&job.path).unwrap();
    assert!(mark.contains("ZoneId=3"), "{mark:?}");
}

fn synchronization(url: String, destination: &Path) -> SyncPolicy {
    SyncPolicy {
        id: Uuid::new_v4().to_string(),
        url,
        destination: destination.to_path_buf(),
        interval_minutes: 60,
        ..Default::default()
    }
}

fn add_synchronization(engine: &Engine, policy: SyncPolicy) -> String {
    let id = policy.id.clone();
    let mut settings = engine.snapshot().settings;
    settings.synchronization_policies.push(policy);
    engine.update_settings(settings).unwrap();
    id
}

#[test]
fn a_synchronized_file_is_marked_as_downloaded() {
    let root = TempDir::new("sync-mark");
    let server = FileServer::start(vec![("/setup.exe".into(), vec![1; 4096], false)]);
    let engine = open(&root);
    for overwrite in [true, false] {
        let destination = root.0.join(format!("overwrite-{overwrite}.exe"));
        let policy = SyncPolicy {
            overwrite,
            ..synchronization(server.url("/setup.exe"), &destination)
        };
        let id = add_synchronization(&engine, policy);
        engine.run_synchronization(id).unwrap();
        wait_until("the synchronized file", || destination.is_file());
        let mark = internet_mark(&destination).unwrap_or_default();
        assert!(mark.contains("ZoneId=3"), "{mark:?}");
    }
    engine.shutdown();
}

fn partial_synchronizations(folder: &Path) -> Vec<String> {
    fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".ssdownload-sync-"))
        .collect()
}

#[test]
fn closing_the_app_during_a_synchronization_leaves_no_partial_file() {
    let root = TempDir::new("sync-exit");
    let server = FileServer::start(vec![("/mirror.bin".into(), vec![1; 4096], true)]);
    let engine = open(&root);
    let folder = root.0.join("mirror");
    let policy = synchronization(server.url("/mirror.bin"), &folder.join("mirror.bin"));
    let id = add_synchronization(&engine, policy);
    engine.run_synchronization(id).unwrap();
    wait_for_hits(&server, "/mirror.bin", 1);
    assert_eq!(partial_synchronizations(&folder).len(), 1);

    engine.shutdown();
    assert_eq!(partial_synchronizations(&folder), Vec::<String>::new());
    // The run was cut short, so it says nothing about the source.
    let engine = open(&root);
    let policy = engine.snapshot().settings.synchronization_policies[0].clone();
    engine.shutdown();
    assert_eq!((policy.last_checked_at, policy.last_error), (None, None));
}

#[test]
fn a_synchronization_removes_the_partial_files_of_runs_that_were_killed() {
    let root = TempDir::new("sync-sweep");
    let server = FileServer::start(vec![("/mirror.bin".into(), vec![1; 4096], false)]);
    let engine = open(&root);
    let folder = root.0.join("mirror");
    fs::create_dir_all(&folder).unwrap();
    let two_days_ago = SystemTime::now() - Duration::from_secs(2 * 86_400);
    let partial = |old: bool, id: &str| {
        let name = format!(".ssdownload-sync-{id}.tmp");
        let file = File::create(folder.join(&name)).unwrap();
        if old {
            file.set_modified(two_days_ago).unwrap();
        }
        name
    };
    partial(true, &Uuid::new_v4().simple().to_string());
    let running = partial(false, &Uuid::new_v4().simple().to_string());
    let foreign = partial(true, "notes");

    let destination = folder.join("mirror.bin");
    let policy = synchronization(server.url("/mirror.bin"), &destination);
    let id = add_synchronization(&engine, policy);
    engine.run_synchronization(id).unwrap();
    wait_until("the synchronized file", || destination.is_file());
    engine.shutdown();
    let mut left = partial_synchronizations(&folder);
    left.sort();
    let mut expected = vec![running, foreign];
    expected.sort();
    assert_eq!(left, expected);
}

#[test]
fn a_synchronization_checked_while_the_clock_was_ahead_runs_again() {
    let root = TempDir::new("sync-clock");
    let server = FileServer::start(vec![("/mirror.bin".into(), vec![1; 4096], false)]);
    let engine = open(&root);
    let destination = root.0.join("mirror.bin");
    let policy = SyncPolicy {
        enabled: true,
        last_checked_at: Some(Utc::now().timestamp() + 30 * 86_400),
        ..synchronization(server.url("/mirror.bin"), &destination)
    };
    add_synchronization(&engine, policy);
    wait_until("the synchronized file", || destination.is_file());
    engine.shutdown();
}

#[test]
fn a_long_name_outside_the_basic_plane_leaves_room_for_every_suffix() {
    // Windows allows 255 UTF-16 units; each of these letters takes two.
    let bold = "\u{1D400}".repeat(180);
    let name = safe_filename(&format!("{bold}.mp4"), "12345678");
    let longest = append_path_suffix(
        &crate::output::numbered(Path::new(&name), 9_999),
        ".ssdownload.part.015",
    );
    let units = longest.to_string_lossy().encode_utf16().count();
    assert!(units <= 255, "{units}");
    let stem = name.strip_suffix(".mp4").unwrap();
    assert!(!stem.is_empty() && stem.chars().all(|letter| letter == '\u{1D400}'));

    let root = TempDir::new("long-name");
    let server = FileServer::start(vec![("/clip.mp4".into(), vec![1; 4096], false)]);
    let engine = open(&root);
    let id = engine
        .add(AddRequest {
            filename: Some(format!("{bold}.mp4")),
            ..file_request(server.url("/clip.mp4"), &root.0.join("out"))
        })
        .unwrap()
        .remove(0);
    wait_until("the download to end", || {
        job_state(&engine, &id).is_terminal()
    });
    let job = job_of(&engine, &id);
    engine.shutdown();
    assert_eq!(job.state, JobState::Completed, "{:?}", job.error);
    assert_eq!(fs::read(&job.path).unwrap(), vec![1; 4096]);
}

#[test]
fn the_shares_of_the_global_limit_add_up_to_it_and_respect_each_own_limit() {
    // (global limit, own limits) -> the limit of each job
    for (global, own, expected) in [
        (0, vec![None, Some(70)], vec![0, 70]),
        (300, vec![None, None, None], vec![100, 100, 100]),
        (300, vec![Some(50), None, None], vec![50, 125, 125]),
        (300, vec![None, Some(500), Some(20)], vec![140, 140, 20]),
        (300, vec![Some(500), Some(500), None], vec![100, 100, 100]),
        (300, vec![Some(30), Some(40)], vec![30, 40]),
        // No share may be 0, which would lift the limit.
        (1, vec![None, None], vec![1, 1]),
        (300, Vec::new(), Vec::new()),
    ] {
        assert_eq!(split_speed_limit(global, &own), expected, "{own:?}");
    }
}

#[test]
fn only_a_retry_that_is_still_to_come_counts_as_work_ahead() {
    let now = Instant::now();
    let retry = |at| HashMap::from([("job".to_owned(), at)]);
    assert!(retry_is_ahead(&retry(now + Duration::from_secs(60)), now));
    // Its time has passed, and a closed window or a hold keeps the job waiting.
    assert!(!retry_is_ahead(&retry(now), now));
    assert!(!retry_is_ahead(&HashMap::new(), now));
}

#[test]
fn a_media_tool_without_a_route_to_the_server_is_tried_again() {
    for message in [
        "<urlopen error [WinError 10051] Ulaşılamayan bir ağda yuva işlemi denendi>",
        "[WinError 10065] A socket operation was attempted to an unreachable host",
        "[Errno 101] Network is unreachable",
        "[Errno 113] No route to host",
    ] {
        assert!(retryable_error(&anyhow!("{message}")), "{message}");
    }
}

#[test]
fn the_version_of_a_synchronized_file_with_a_long_name_fits_into_a_file_name() {
    let sha256 = "a".repeat(64);
    let version = |name: &str| {
        let path = synchronized_version_path(Path::new(name), &sha256).unwrap();
        path.to_str().unwrap().to_owned()
    };
    assert_eq!(version("short.zip"), format!("short.{sha256}.zip"));
    let long = version(&format!("{}.zip", "\u{1d400}".repeat(120)));
    assert!(utf16_len(&long) <= 255, "{}", utf16_len(&long));
    assert!(long.ends_with(&format!("\u{1d400}.{sha256}.zip")), "{long}");
}

/// Adds a job that starts in an hour, so that it waits without a worker.
fn add_for_later(engine: &Engine, server: &FileServer, path: &str, root: &TempDir) -> String {
    engine
        .add(AddRequest {
            start_at: Some(Utc::now().timestamp() + 3600),
            ..file_request(server.url(path), &root.0.join("out"))
        })
        .unwrap()
        .remove(0)
}

#[test]
fn removing_a_selection_does_not_end_the_queue_it_empties() {
    let root = TempDir::new("remove-selection");
    let server = FileServer::start(vec![
        ("/done.bin".into(), vec![1; 4096], false),
        ("/later.bin".into(), vec![2; 4096], false),
    ]);
    let engine = open(&root);
    notify_when_the_default_queue_finishes(&engine);
    let later = add_for_later(&engine, &server, "/later.bin", &root);
    let done = add(&engine, &server, "/done.bin", &root);
    wait_for_state(&engine, &done, JobState::Completed);
    let file = job_of(&engine, &done).path;

    // Without the job that waits, the queue would hold completed jobs only.
    engine.remove_jobs(vec![later, done], false).unwrap();
    thread::sleep(SETTLE);
    let snapshot = engine.snapshot();
    assert!(snapshot.jobs.is_empty());
    assert!(
        snapshot.completion_events.is_empty(),
        "{:?}",
        snapshot.completion_events
    );
    assert!(file.exists());
    engine.shutdown();
}

#[test]
fn a_selection_is_paused_and_resumed_without_the_jobs_that_cannot_be() {
    let root = TempDir::new("pause-selection");
    let server = FileServer::start(vec![
        ("/done.bin".into(), vec![1; 4096], false),
        ("/later.bin".into(), vec![2; 4096], false),
    ]);
    let engine = open(&root);
    let failed = add(&engine, &server, "/missing.bin", &root);
    wait_for_state(&engine, &failed, JobState::Failed);
    let done = add(&engine, &server, "/done.bin", &root);
    wait_for_state(&engine, &done, JobState::Completed);
    let later = add_for_later(&engine, &server, "/later.bin", &root);

    let selection = vec![done.clone(), failed.clone(), later.clone()];
    engine.pause_jobs(selection).unwrap();
    assert_eq!(job_state(&engine, &later), JobState::Paused);
    assert_eq!(job_state(&engine, &failed), JobState::Failed);
    assert_eq!(job_state(&engine, &done), JobState::Completed);

    engine
        .resume_jobs(vec![done.clone(), later.clone()])
        .unwrap();
    assert_eq!(job_state(&engine, &later), JobState::Scheduled);
    assert_eq!(job_state(&engine, &done), JobState::Completed);

    engine.pause_jobs(vec![done]).unwrap_err();
    engine
        .remove_jobs(vec!["unknown".into()], false)
        .unwrap_err();
    engine.shutdown();
}

#[test]
fn shut_down_when_done_counts_down_once_every_queue_is_done() {
    let root = TempDir::new("shutdown-when-done");
    let server = FileServer::start(vec![
        ("/first.bin".into(), vec![1; 4096], true),
        ("/second.bin".into(), vec![2; 4096], false),
    ]);
    let engine = open(&root);
    let out = root.0.join("out");
    let queue = engine.create_queue("Second".into()).unwrap();
    let countdown = || engine.snapshot().completion_countdown;

    // The download is in a named queue, and no queue has a completion action of its own.
    engine.set_shutdown_when_done(true).unwrap();
    let first = engine
        .add(queued_in(server.url("/first.bin"), &out, &queue))
        .unwrap()
        .remove(0);
    wait_for_hits(&server, "/first.bin", 1);
    assert!(engine.snapshot().shutdown_when_done);
    assert!(countdown().is_none());
    server.release();
    wait_for_state(&engine, &first, JobState::Completed);
    wait_until("the countdown", || countdown().is_some());
    let shown = countdown().unwrap();
    assert_eq!(
        shown.action,
        CompletionAction::ShutdownComputer {
            countdown_seconds: 60
        }
    );
    assert!((1..=60).contains(&shown.remaining_seconds), "{shown:?}");

    // Switched off it stops, and switched on over a finished list it waits for a download.
    engine.set_shutdown_when_done(false).unwrap();
    assert!(countdown().is_none());
    engine.set_shutdown_when_done(true).unwrap();
    thread::sleep(SETTLE);
    assert!(countdown().is_none());

    let second = add(&engine, &server, "/second.bin", &root);
    wait_until("the countdown", || countdown().is_some());
    // Some downloads fewer leave the countdown alone. An empty list ends it, and the option waits
    // for the next download.
    engine.remove_jobs(vec![first], false).unwrap();
    assert!(countdown().is_some());
    engine.remove_jobs(vec![second], false).unwrap();
    assert!(countdown().is_none());
    add(&engine, &server, "/second.bin", &root);
    wait_until("the countdown", || countdown().is_some());
    engine.clear_completed().unwrap();
    assert!(countdown().is_none());
    thread::sleep(SETTLE);
    assert!(countdown().is_none());
    assert!(engine.snapshot().shutdown_when_done);

    add(&engine, &server, "/second.bin", &root);
    wait_until("the countdown", || countdown().is_some());
    engine
        .cancel_completion_action(countdown().unwrap().queue_id)
        .unwrap();
    thread::sleep(SETTLE);
    let snapshot = engine.snapshot();
    assert!(snapshot.completion_countdown.is_none());
    assert!(!snapshot.shutdown_when_done);
    assert!(snapshot
        .settings
        .queues
        .iter()
        .all(|queue| queue.completion == CompletionAction::None));
    engine.shutdown();
}

/// Sensors that keep the engine waiting while the test holds `stall`.
struct StallingSensors {
    fake: FakeSensors,
    stall: Arc<Mutex<()>>,
}

impl Sensors for StallingSensors {
    fn connection_is_metered(&mut self) -> bool {
        self.fake.connection_is_metered()
    }
    fn battery_saver_is_on(&mut self) -> bool {
        self.fake.battery_saver_is_on()
    }
    fn reach(&mut self) -> Reach {
        self.fake.reach()
    }
    fn keep_awake(&mut self, wanted: bool) {
        self.fake.keep_awake(wanted);
    }
    fn now(&self) -> Instant {
        drop(self.stall.lock().unwrap());
        self.fake.now()
    }
}

#[test]
fn the_time_before_a_countdown_began_is_not_taken_off_its_notice() {
    let root = TempDir::new("countdown-stall");
    let server = FileServer::start(vec![("/held.bin".into(), vec![1; 4096], true)]);
    let stall = Arc::new(Mutex::new(()));
    let sensors = StallingSensors {
        fake: FakeSensors::default(),
        stall: stall.clone(),
    };
    let paths = AppPaths::new(root.0.clone()).unwrap();
    let engine = Engine::open_with(paths, Box::new(sensors), HOLD_POLL).unwrap();
    let notice = Duration::from_secs(1);
    let queue = QueuePolicy {
        completion: CompletionAction::ShutdownComputer {
            countdown_seconds: notice.as_secs() as u32,
        },
        ..engine.snapshot().settings.queues[0].clone()
    };
    engine.update_queue_policy(queue).unwrap();
    add(&engine, &server, "/held.bin", &root);
    wait_for_hits(&server, "/held.bin", 1);

    // The download ends while the engine is held up for longer than the notice.
    let held = stall.lock().unwrap();
    server.release();
    thread::sleep(2 * notice);
    let earliest = Instant::now();
    drop(held);
    wait_until("the shutdown request", || {
        !engine.snapshot().completion_events.is_empty()
    });
    let given = earliest.elapsed();
    engine.shutdown();
    assert!(given >= notice, "only {given:?} of {notice:?} were given");
}

#[test]
fn a_shutdown_switches_shut_down_when_done_off_and_every_event_has_its_own_number() {
    let root = TempDir::new("shutdown-once");
    let server = FileServer::start(vec![
        ("/first.bin".into(), vec![1; 4096], false),
        ("/second.bin".into(), vec![2; 4096], false),
    ]);
    let engine = open(&root);
    let queue = QueuePolicy {
        completion: CompletionAction::ShutdownComputer {
            countdown_seconds: 0,
        },
        ..engine.snapshot().settings.queues[0].clone()
    };
    engine.update_queue_policy(queue.clone()).unwrap();
    engine.set_shutdown_when_done(true).unwrap();
    for (count, path) in [(1, "/first.bin"), (2, "/second.bin")] {
        add(&engine, &server, path, &root);
        wait_until("the shutdown request", || {
            engine.snapshot().completion_events.len() == count
        });
        assert!(!engine.snapshot().shutdown_when_done);
    }
    let snapshot = engine.snapshot();
    let ids = snapshot.completion_events.iter().map(|event| event.id);
    assert_eq!(ids.collect::<Vec<_>>(), [1, 2]);
    // The action the user gave the queue is not one-time.
    assert_eq!(snapshot.settings.queues[0].completion, queue.completion);
    engine.shutdown();
}
