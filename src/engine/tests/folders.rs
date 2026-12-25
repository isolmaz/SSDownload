//! Where files go: folder rules by the first and the final name, and the folder of a download that
//! the user changes while it is not running.

use super::*;
use crate::recovery::tests::AnotherDrive;
use crate::test_http::{Config, Server, TempDir};
use std::os::windows::fs::OpenOptionsExt;

const SIZE: u64 = 2 * 1024 * 1024 + 5;

fn rule(host: &str, extensions: &[&str], destination: &Path) -> FolderRule {
    FolderRule {
        id: format!("{host}-{}", extensions.join("-")),
        host: host.into(),
        extensions: extensions.iter().map(|part| part.to_string()).collect(),
        destination: destination.to_path_buf(),
        enabled: true,
        ..Default::default()
    }
}

/// An engine that saves to the folder `out` of `root` and has `rules`.
fn open(root: &TempDir, rules: Vec<FolderRule>) -> Engine {
    let engine = Engine::open(AppPaths::new(root.0.clone()).unwrap()).unwrap();
    let mut settings = engine.snapshot().settings;
    settings.download_dir = root.0.join("out");
    settings.folder_rules = rules;
    engine.update_settings(settings).unwrap();
    engine
}

/// A download without a name or a folder of its own.
fn request(url: String) -> AddRequest {
    AddRequest {
        url,
        kind: DownloadKind::File,
        connections: Some(1),
        ..Default::default()
    }
}

/// The names in `folder`, those of files that are being downloaded and of claims included.
fn names(folder: &Path) -> Vec<String> {
    let mut names = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn wait_for_state(engine: &Engine, id: &str, state: JobState) {
    wait_until("the state of the job", || job_state(engine, id) == state);
}

fn paths(root: &TempDir) -> AppPaths {
    AppPaths::new(root.0.clone()).unwrap()
}

#[test]
fn a_rule_for_file_types_takes_their_files_from_every_host() {
    let archives = Path::new(r"C:\Archives");
    let example = Path::new(r"C:\Example");
    let mut rules = vec![
        rule("", &["zip", "TAR.GZ"], archives),
        rule("example.com", &[], example),
    ];
    let folder = |rules: &[FolderRule], url: &str, name: Option<&str>| {
        let url = Url::parse(url).unwrap();
        matching_folder(rules, &url, DownloadKind::File, name)
    };
    let other = "https://other.example/get";
    for name in ["a.zip", "A.ZIP", "a.b.zip", "a.tar.gz"] {
        assert_eq!(
            folder(&rules, other, Some(name)).as_deref(),
            Some(archives),
            "{name}"
        );
    }
    for name in [Some("a.pdf"), Some("zip"), Some(".zip"), Some("a.gz"), None] {
        assert_eq!(folder(&rules, other, name), None, "{name:?}");
    }
    // With the same priority the rule for the host is the closer one.
    let known = "https://example.com/get";
    assert_eq!(
        folder(&rules, known, Some("a.zip")).as_deref(),
        Some(example)
    );
    rules[0].priority = 1;
    assert_eq!(
        folder(&rules, known, Some("a.zip")).as_deref(),
        Some(archives)
    );
    assert_eq!(
        folder(&rules, known, Some("a.pdf")).as_deref(),
        Some(example)
    );
}

#[test]
fn the_name_the_server_gives_a_file_decides_its_folder_unless_the_user_chose_one() {
    let root = TempDir::new("rule-final-name");
    let server = Server::start(Config {
        size: 1000,
        content_disposition: Some("attachment; filename=\"report.pdf\"".into()),
        ..Config::default()
    });
    let (out, documents) = (root.0.join("out"), root.0.join("documents"));
    let engine = open(&root, vec![rule("", &["pdf"], &documents)]);
    let by_rule = engine
        .add(request(server.url("/get")))
        .unwrap()
        .remove(0);
    wait_for_state(&engine, &by_rule, JobState::Completed);
    let chosen = engine
        .add(AddRequest {
            directory: Some(out.clone()),
            ..request(server.url("/get"))
        })
        .unwrap()
        .remove(0);
    wait_for_state(&engine, &chosen, JobState::Completed);
    let done = [&by_rule, &chosen].map(|id| shown_job(&engine, id));
    engine.shutdown();
    assert_eq!(done[0].path, documents.join("report.pdf"));
    assert_eq!(done[0].error, None);
    assert_eq!(done[1].path, out.join("report.pdf"));
    assert_eq!(names(&documents), ["report.pdf"]);
    assert_eq!(names(&out), ["report.pdf"]);
}

/// Downloads `file.bin` of `server` in `out` with a rule that sends `report.pdf` to `documents`.
fn run_with_a_rule(root: &TempDir, server: &Server, documents: &Path) -> (Job, TransferResult) {
    let (job, _) = job_with_a_work_folder(&root.0, server.url("/get"));
    let settings = Settings {
        download_dir: root.0.join("out"),
        folder_rules: vec![rule("", &["pdf"], documents)],
        ..Settings::default()
    };
    let allocation = ConnectionAllocation {
        direct: 1,
        media_fragments: 0,
        usage_modes: UsageModes::default(),
    };
    let done = run_job(
        &paths(root),
        &job,
        &|| settings.clone(),
        &TransferControl::default(),
        &NetworkGovernor::new(2),
        allocation,
        &mut |_| {},
    )
    .unwrap_or_else(|error| panic!("{error:#}"));
    (job, done)
}

#[test]
fn a_finished_file_reaches_the_folder_of_its_rule_on_another_drive() {
    let root = TempDir::new("rule-other-drive");
    let server = Server::start(Config {
        size: SIZE,
        content_disposition: Some("attachment; filename=\"report.pdf\"".into()),
        ..Config::default()
    });
    let documents = root.0.join("documents");
    let _drive = AnotherDrive::new();
    let (mut job, done) = run_with_a_rule(&root, &server, &documents);
    assert_eq!(done.path, documents.join("report.pdf"));
    assert_eq!(done.warning, None);
    assert_eq!(
        crate::test_http::file_sha256(&done.path),
        crate::test_http::pattern_sha256(1, SIZE)
    );
    job.path = done.path;
    crate::recovery::acknowledge(&paths(&root), &job).unwrap();
    assert_eq!(names(&documents), ["report.pdf"]);
    assert_eq!(names(&root.0.join("out")), [""; 0]);
    assert!(crate::recovery::begun_moves(&paths(&root)).is_empty());
}

#[test]
fn a_file_whose_rule_names_a_folder_that_cannot_be_made_stays_with_a_note() {
    let root = TempDir::new("rule-no-folder");
    let server = Server::start(Config {
        size: 1000,
        content_disposition: Some("attachment; filename=\"report.pdf\"".into()),
        ..Config::default()
    });
    fs::write(root.0.join("blocker"), b"x").unwrap();
    let documents = root.0.join("blocker").join("documents");
    let (_, done) = run_with_a_rule(&root, &server, &documents);
    assert_eq!(done.path, root.0.join("out").join("report.pdf"));
    let note = done.warning.unwrap();
    assert!(note.contains(&documents.display().to_string()), "{note}");
}

/// A paused download of `file.bin` with its first part on the disk.
fn paused_with_a_part(engine: &Engine, server: &Server) -> String {
    let id = engine
        .add(request(server.url("/file.bin")))
        .unwrap()
        .remove(0);
    wait_until("the first part", || {
        shown_job(engine, &id).downloaded >= 1024 * 1024
    });
    engine.pause(&id).unwrap();
    id
}

/// Serves the first MiB at once and the rest slowly.
fn slow_server() -> Server {
    Server::start(Config {
        size: SIZE,
        burst: 1024 * 1024,
        throttle: Some(128 * 1024),
        ..Config::default()
    })
}

/// Changes the folder once the run that was paused has ended.
fn change_folder(engine: &Engine, id: &str, folder: &Path) {
    wait_until("the folder to change", || {
        engine.change_folder(vec![id.to_owned()], folder).is_ok()
    });
}

#[test]
fn a_paused_download_goes_on_in_the_folder_the_user_moves_it_to() {
    for another_drive in [false, true] {
        let root = TempDir::new("change-folder");
        let server = slow_server();
        let engine = open(&root, Vec::new());
        let id = paused_with_a_part(&engine, &server);
        let moved = root.0.join("moved");
        fs::create_dir_all(&moved).unwrap();
        // The name is taken there, so the download gets a number and its parts with it.
        fs::write(moved.join("file.bin"), b"another file").unwrap();

        let drive = another_drive.then(AnotherDrive::new);
        change_folder(&engine, &id, &moved);
        drop(drive);
        let job = shown_job(&engine, &id);
        assert_eq!(job.state, JobState::Paused);
        assert_eq!(job.path, moved.join("file (1).bin"));
        assert_eq!(job.name, "file (1).bin");
        assert_eq!(job.request.directory.as_deref(), Some(moved.as_path()));
        assert_eq!(names(&root.0.join("out")), [""; 0], "{another_drive}");
        assert!(crate::recovery::begun_moves(&paths(&root)).is_empty());

        let sent = server.body_bytes_sent();
        engine.resume(&id).unwrap();
        wait_for_state(&engine, &id, JobState::Completed);
        let fetched = server.body_bytes_sent() - sent;
        engine.shutdown();
        assert!(fetched < SIZE - 512 * 1024, "{fetched} bytes fetched again");
        assert_eq!(names(&moved), ["file (1).bin", "file.bin"]);
        assert_eq!(
            crate::test_http::file_sha256(&moved.join("file (1).bin")),
            crate::test_http::pattern_sha256(1, SIZE)
        );
    }
}

#[test]
fn a_change_of_folder_that_fails_leaves_the_download_as_it_was() {
    let root = TempDir::new("change-folder-fails");
    let server = slow_server();
    let engine = open(&root, Vec::new());
    let id = paused_with_a_part(&engine, &server);
    // Waits for the run to end: the job is in this folder already.
    let out = root.0.join("out");
    change_folder(&engine, &id, &out);
    let before = shown_job(&engine, &id);
    let part = append_path_suffix(
        &before.work_dir.clone().unwrap().join("file.bin"),
        ".ssdownload.part",
    );
    let moved = root.0.join("moved");

    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&part)
        .unwrap();
    let error = engine
        .change_folder(vec![id.clone()], &moved)
        .unwrap_err()
        .to_string();
    drop(held);
    assert!(error.starts_with("file.bin: "), "{error}");
    let after = shown_job(&engine, &id);
    assert_eq!(after.path, before.path);
    assert_eq!(after.work_dir, before.work_dir);
    assert_eq!(after.state, JobState::Paused);
    assert!(part.exists());
    assert_eq!(names(&moved), [""; 0]);

    // A copy that is stopped halfway leaves nothing either.
    let drive = AnotherDrive::new();
    let change = engine
        .request(|reply| Command::BeginFolderChange(id.clone(), moved.clone(), reply))
        .unwrap()
        .unwrap();
    crate::recovery::relocate(&change.job, &change.to, &|| true).unwrap_err();
    drop(drive);
    engine
        .ask(|reply| {
            Message::Worker(WorkerEvent::FolderChanged {
                id: id.clone(),
                result: Err("stopped".into()),
                reply,
            })
        })
        .unwrap_err();
    assert_eq!(shown_job(&engine, &id).path, before.path);
    assert_eq!(names(&moved), [""; 0]);

    engine.resume(&id).unwrap();
    wait_for_state(&engine, &id, JobState::Completed);
    engine.shutdown();
    assert_eq!(names(&out), ["file.bin"]);
}

#[test]
fn a_job_waits_while_its_files_move_and_can_be_removed_meanwhile() {
    let root = TempDir::new("change-folder-busy");
    let server = slow_server();
    let engine = open(&root, Vec::new());
    let id = paused_with_a_part(&engine, &server);
    let (out, moved) = (root.0.join("out"), root.0.join("moved"));
    change_folder(&engine, &id, &out);
    fs::create_dir_all(&moved).unwrap();
    let change = engine
        .request(|reply| Command::BeginFolderChange(id.clone(), moved.clone(), reply))
        .unwrap()
        .unwrap();
    engine.resume(&id).unwrap();
    thread::sleep(Duration::from_millis(600));
    assert_eq!(job_state(&engine, &id), JobState::Queued);
    assert!(engine.change_folder(vec![id.clone()], &out).is_err());

    engine.remove(&id, false).unwrap();
    assert!(change.control.stop_requested());
    engine
        .ask(|reply| {
            Message::Worker(WorkerEvent::FolderChanged {
                id: id.clone(),
                result: Err("stopped".into()),
                reply,
            })
        })
        .unwrap();
    assert!(engine.snapshot().jobs.is_empty());
    engine.shutdown();
    assert_eq!(names(&out), [""; 0]);
    assert_eq!(names(&moved), [""; 0]);
}

#[test]
fn a_change_of_folder_the_app_did_not_live_to_end_is_ended_when_it_opens() {
    for arrived in [true, false] {
        let root = TempDir::new("change-folder-crash");
        let app = paths(&root);
        let (mut job, output) = job_with_a_work_folder(&root.0, "http://127.0.0.1:9/a".into());
        job.state = JobState::Paused;
        let scratch = crate::recovery::prepare_work(&job).unwrap();
        fs::write(append_path_suffix(&scratch, ".ssdownload.part"), b"part").unwrap();
        let mut store = Store::open(&app.database).unwrap();
        store.save_job(&job).unwrap();
        drop(store);
        let moved = root.0.join("moved");
        fs::create_dir_all(&moved).unwrap();
        let to = moved.join("file.bin");
        crate::recovery::claim(&to, &job.id).unwrap();
        crate::recovery::record_move(&app, &job, &to, true).unwrap();
        let drive = AnotherDrive::new();
        let copied = crate::recovery::relocate(&job, &to, &|| !arrived);
        drop(drive);
        assert_eq!(copied.is_ok(), arrived);

        let engine = Engine::open(app.clone()).unwrap();
        let shown = shown_job(&engine, &job.id);
        engine.shutdown();
        let (here, left) = if arrived {
            (&to, &output)
        } else {
            (&output, &to)
        };
        assert_eq!(&shown.path, here, "{arrived}");
        assert_eq!(&stored_job(&app, &job.id).path, here, "{arrived}");
        assert_eq!(names(left.parent().unwrap()), [""; 0], "{arrived}");
        assert_eq!(
            fs::read(append_path_suffix(
                &shown.work_dir.unwrap().join("file.bin"),
                ".ssdownload.part"
            ))
            .unwrap(),
            b"part"
        );
        assert!(crate::recovery::begun_moves(&app).is_empty());
    }
}

#[test]
fn a_request_sent_again_finds_its_job_after_the_folder_changed() {
    let root = TempDir::new("change-folder-again");
    let engine = open(&root, Vec::new());
    let sent = AddRequest {
        request_id: Some("from-the-browser".into()),
        start_at: Some(Utc::now().timestamp() + 3600),
        ..request("http://127.0.0.1:9/file.bin".into())
    };
    let ids = engine.add(sent.clone()).unwrap();
    engine
        .change_folder(ids.clone(), &root.0.join("moved"))
        .unwrap();
    assert_eq!(engine.add(sent).unwrap(), ids);
    engine.shutdown();
}
