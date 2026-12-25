//! The program that is started for each finished file, with this test program in its place.

use super::*;
use crate::test_http::TempDir;

/// What the program below was started with is left in this folder beside the folder of the file.
const SEEN: &str = "seen";

/// Is beside `SEEN` once the program below has found another one still running.
const TOGETHER: &str = "together";

/// The program below stays open for a file of this name until `CLOSED` is beside `SEEN`.
const STAYS_OPEN: &str = "stays open.mp4";
const CLOSED: &str = "closed";

/// Not a test of its own: `program` starts this test program again to run it alone, with the path
/// of a finished file as one more filter of the tests to run. It leaves that path in `SEEN`.
#[test]
fn leaves_the_path_it_was_started_with() {
    let Some(file) = std::env::args_os()
        .skip_while(|argument| argument != "--exact")
        .nth(2)
    else {
        return;
    };
    let folder = Path::new(&file).parent().and_then(Path::parent).unwrap();
    let seen = folder.join(SEEN);
    fs::create_dir_all(&seen).unwrap();
    let running = folder.join("running");
    if Path::new(&file).ends_with(STAYS_OPEN) {
        wait_until("the test to close it", || folder.join(CLOSED).exists());
    } else if fs::create_dir(&running).is_ok() {
        thread::sleep(Duration::from_millis(300));
        fs::remove_dir(&running).unwrap();
    } else {
        fs::write(folder.join(TOGETHER), b"").unwrap();
    }
    let size = fs::metadata(&file).map_or(0, |file| file.len());
    let line = format!("{size} {}", Path::new(&file).display());
    // Complete from the first moment a test looks at it.
    let temporary = folder.join(Uuid::new_v4().to_string());
    fs::write(&temporary, line).unwrap();
    fs::rename(&temporary, seen.join(Uuid::new_v4().to_string())).unwrap();
}

/// The settings that start the test above for each file.
fn with_program(mut settings: Settings, root: &TempDir) -> Settings {
    let module = module_path!().split_once("::").unwrap().1;
    settings.download_dir = root.0.join("out");
    settings.file_program = std::env::current_exe().unwrap();
    settings.file_program_arguments =
        format!("--exact {module}::leaves_the_path_it_was_started_with {{file}}");
    settings
}

/// What the program was started with, once for each time.
fn seen(root: &TempDir) -> Vec<String> {
    let mut seen = fs::read_dir(root.0.join(SEEN))
        .into_iter()
        .flatten()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect::<Vec<_>>();
    seen.sort();
    seen
}

fn open(root: &TempDir) -> Engine {
    Engine::open(AppPaths::new(root.0.clone()).unwrap()).unwrap()
}

#[test]
fn the_program_gets_each_finished_file_once_whatever_its_name_is() {
    let root = TempDir::new("file program");
    let server = FileServer::start(vec![("/a".into(), b"12345".to_vec(), false)]);
    let engine = open(&root);
    engine
        .update_settings(with_program(engine.snapshot().settings, &root))
        .unwrap();
    let names = [
        "a b & c.bin",
        "%TEMP% ^ (1) 'ş' {file}.bin",
        "--ignored; $(x) `y`.bin",
    ];
    let mut expected = Vec::new();
    for name in names {
        let id = engine
            .add(AddRequest {
                filename: Some(name.into()),
                ..file_request(server.url("/a"), &root.0.join("out"))
            })
            .unwrap()
            .remove(0);
        wait_until("the download", || {
            job_state(&engine, &id) == JobState::Completed
        });
        let path = shown_job(&engine, &id).path;
        assert_eq!(path.file_name().unwrap().to_str(), Some(name));
        expected.push(format!("5 {}", path.display()));
    }
    expected.sort();
    wait_until("the program", || seen(&root).len() >= expected.len());
    engine.shutdown();
    open(&root).shutdown();
    thread::sleep(Duration::from_millis(600));
    assert_eq!(seen(&root), expected);
}

#[test]
fn a_file_completed_from_its_record_gets_the_program_the_first_time_only() {
    let root = TempDir::new("file-program-recovered");
    let paths = AppPaths::new(root.0.clone()).unwrap();
    // The app stopped after it published the file and before it saved that the job is complete.
    let (mut job, output) = job_with_a_work_folder(&root.0, "http://127.0.0.1:9/a".into());
    job.state = JobState::Downloading;
    let result = crate::recovery::prepare_work(&job).unwrap();
    fs::write(&result, b"12345").unwrap();
    crate::recovery::publish(
        &paths,
        &job,
        TransferResult {
            path: result,
            bytes: 5,
            warning: None,
        },
    )
    .unwrap();
    let mut store = Store::open(&paths.database).unwrap();
    store.save_job(&job).unwrap();
    store
        .save_settings(&with_program(Settings::first_run(), &root))
        .unwrap();
    drop(store);
    for _ in 0..2 {
        let engine = open(&root);
        assert_eq!(job_state(&engine, &job.id), JobState::Completed);
        wait_until("the program", || !seen(&root).is_empty());
        engine.shutdown();
    }
    thread::sleep(Duration::from_millis(600));
    assert_eq!(seen(&root), [format!("5 {}", output.display())]);
}

#[test]
fn a_synchronized_file_gets_the_program_when_its_content_is_new() {
    let root = TempDir::new("file-program-sync");
    let server = FileServer::start(vec![("/mirror.bin".into(), b"12345".to_vec(), false)]);
    let engine = open(&root);
    let id = Uuid::new_v4().to_string();
    let mut settings = with_program(engine.snapshot().settings, &root);
    let destination = settings.download_dir.join("mirror.bin");
    fs::create_dir_all(&settings.download_dir).unwrap();
    settings.synchronization_policies.push(SyncPolicy {
        id: id.clone(),
        url: server.url("/mirror.bin"),
        destination: destination.clone(),
        interval_minutes: 60,
        overwrite: true,
        ..Default::default()
    });
    engine.update_settings(settings).unwrap();
    // The second run finds the same content. The third one starts when the second has ended.
    for _ in 0..3 {
        wait_until("a synchronization to start", || {
            engine.run_synchronization(id.clone()).is_ok()
        });
    }
    wait_until("the program", || !seen(&root).is_empty());
    engine.shutdown();
    thread::sleep(Duration::from_millis(600));
    assert_eq!(seen(&root), [format!("5 {}", destination.display())]);
}

#[test]
fn the_programs_for_the_files_of_one_job_run_one_after_another() {
    let root = TempDir::new("file-program-turns");
    let settings = with_program(Settings::default(), &root);
    let out = root.0.join("out");
    fs::create_dir_all(&out).unwrap();
    let files = ["1.mp4", "2.mp4", "3.mp4", "4.mp4"].map(|name| out.join(name));
    for file in &files {
        fs::write(file, b"12345").unwrap();
    }
    let (sender, _receiver) = mpsc::sync_channel(CHANNEL_CAPACITY);
    run_for(&settings, files.to_vec(), None, &sender);
    wait_until("the programs", || seen(&root).len() == files.len());
    assert_eq!(
        seen(&root),
        files.map(|file| format!("5 {}", file.display()))
    );
    assert!(!root.0.join(TOGETHER).exists());
}

#[test]
fn a_program_that_stays_open_does_not_leave_the_next_file_without_one() {
    let root = TempDir::new("file-program-stays");
    let settings = with_program(Settings::default(), &root);
    let out = root.0.join("out");
    fs::create_dir_all(&out).unwrap();
    let files = [STAYS_OPEN, "2.mp4"].map(|name| out.join(name));
    for file in &files {
        fs::write(file, b"12345").unwrap();
    }
    let (sender, _receiver) = mpsc::sync_channel(CHANNEL_CAPACITY);
    run_for(&settings, files.to_vec(), None, &sender);
    wait_until("the second program", || !seen(&root).is_empty());
    assert_eq!(seen(&root), [format!("5 {}", files[1].display())]);
    fs::write(root.0.join(CLOSED), b"").unwrap();
    wait_until("the first program to end", || seen(&root).len() == 2);
}

#[test]
fn a_program_that_cannot_be_started_is_reported_and_the_file_stays_complete() {
    let root = TempDir::new("file-program-missing");
    let server = FileServer::start(vec![("/a.bin".into(), b"12345".to_vec(), false)]);
    let engine = open(&root);
    let mut settings = with_program(engine.snapshot().settings, &root);
    settings.file_program = root.0.join("missing.exe");
    engine.update_settings(settings).unwrap();
    let id = engine
        .add(file_request(server.url("/a.bin"), &root.0.join("out")))
        .unwrap()
        .remove(0);
    wait_until("the warning", || {
        engine
            .snapshot()
            .warning
            .is_some_and(|warning| warning.contains("(a.bin)"))
    });
    let job = shown_job(&engine, &id);
    engine.shutdown();
    assert_eq!(job.state, JobState::Completed);
    assert_eq!(job.error, None);
    let failed = crate::logging::recorded_job_events(&id)
        .iter()
        .filter(|event| format!("{event:?}").contains("job.program"))
        .count();
    assert_eq!(failed, 1);
}
