//! Where files go: folder rules by the first and the final name, and the folder of a download that
//! the user changes while it is not running.

use super::*;
use crate::recovery::tests::{
    hold_for_a_moment, junction, AnotherDrive, OnFat, Share, WriteProtected,
};
use crate::test_http::{Config, Document, Server, TempDir};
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
    let by_rule = engine.add(request(server.url("/get"))).unwrap().remove(0);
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

#[test]
fn a_failed_clean_up_is_added_to_the_note_a_finished_file_already_has() {
    let root = TempDir::new("rule-note-kept");
    let server = report_server();
    let documents = root.0.join("documents");
    fs::write(&documents, b"no folder").unwrap();
    let engine = open(&root, vec![rule("", &["pdf"], &documents)]);
    let daily_window = |closed: bool| {
        let start = Local::now() + chrono::Duration::hours(2);
        let end = start + chrono::Duration::hours(1);
        let mut settings = engine.snapshot().settings;
        settings.schedule_enabled = closed;
        settings.schedule_start = start.format("%H:%M").to_string();
        settings.schedule_end = end.format("%H:%M").to_string();
        engine.update_settings(settings).unwrap();
    };
    daily_window(true);
    let id = engine.add(request(server.url("/get"))).unwrap().remove(0);
    // Another program keeps a file in the work folder open.
    let work = shown_job(&engine, &id).work_dir.unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join(".job"), &id).unwrap();
    let held = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(work.join(".held.tmp"))
        .unwrap();
    daily_window(false);
    wait_for_state(&engine, &id, JobState::Completed);
    let (note, warning) = (
        shown_job(&engine, &id).error.unwrap(),
        engine.snapshot().warning.unwrap(),
    );
    engine.shutdown();
    drop(held);
    assert!(note.contains(documents.to_str().unwrap()), "{note}");
    assert!(note.ends_with(&format!("; {warning}")), "{note}\n{warning}");
}

/// Downloads `file.bin` of `server` in `out` with a rule that sends `report.pdf` to `documents`.
fn try_with_a_rule(
    root: &TempDir,
    server: &Server,
    documents: &Path,
) -> (Job, Result<TransferResult>) {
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
    );
    (job, done)
}

/// `try_with_a_rule` for a file that reaches its place.
fn run_with_a_rule(root: &TempDir, server: &Server, documents: &Path) -> (Job, TransferResult) {
    let (job, done) = try_with_a_rule(root, server, documents);
    (job, done.unwrap_or_else(|error| panic!("{error:#}")))
}

/// Serves a small file that it names `report.pdf`.
fn report_server() -> Server {
    Server::start(Config {
        size: 1000,
        content_disposition: Some("attachment; filename=\"report.pdf\"".into()),
        ..Config::default()
    })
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

/// Other paths that lead to `folder`: through a junction, as Windows writes long paths, and over
/// the administrative share of its drive where this computer lets the test use it.
fn other_names(root: &TempDir, folder: &Path) -> Vec<PathBuf> {
    let link = root.0.join("link");
    fs::create_dir_all(folder).unwrap();
    junction(&link, folder);
    let plain = folder.to_str().unwrap();
    let share = plain.replacen(':', "$", 1);
    let mut names = vec![link, PathBuf::from(format!(r"\\?\{plain}"))];
    names.extend(
        ["localhost", "127.0.0.1"]
            .map(|host| PathBuf::from(format!(r"\\{host}\{share}")))
            .into_iter()
            .filter(|name| name.is_dir()),
    );
    names
}

#[test]
fn a_rule_that_gives_the_folder_of_the_download_another_name_leaves_the_file_there() {
    let server = Server::start(Config {
        size: 1000,
        content_disposition: Some("attachment; filename=\"report.pdf\"".into()),
        ..Config::default()
    });
    for index in 0.. {
        let root = TempDir::new("rule-same-folder");
        let out = root.0.join("out");
        let names = other_names(&root, &out);
        let Some(name) = names.get(index) else {
            break;
        };
        let (_, done) = run_with_a_rule(&root, &server, name);
        assert_eq!(done.path, out.join("report.pdf"), "{}", name.display());
        assert_eq!(done.warning, None, "{}", name.display());
        assert_eq!(fs::metadata(&done.path).unwrap().len(), 1000);
    }
}

#[test]
fn a_rule_that_names_the_folder_through_another_share_leaves_the_file_there() {
    let root = TempDir::new("rule-other-share");
    let (out, link) = (root.0.join("out"), root.0.join("link"));
    fs::create_dir_all(&out).unwrap();
    junction(&link, &out);
    let _share = Share::new(&link);
    let _drive = AnotherDrive::new();
    let (_, done) = run_with_a_rule(&root, &report_server(), &link);
    assert_eq!(done.path, out.join("report.pdf"));
    assert_eq!(done.warning, None);
    assert_eq!(fs::metadata(&done.path).unwrap().len(), 1000);
}

#[test]
fn a_folder_with_the_identity_of_the_one_of_the_download_is_another_one() {
    let root = TempDir::new("rule-same-identity");
    // As drives show it that are copies of each other: a folder of this name in a folder of this
    // name has the identity of `out`.
    let documents = root
        .0
        .join("copy")
        .join(root.0.file_name().unwrap())
        .join("out");
    fs::create_dir_all(&documents).unwrap();
    let _fat = OnFat::new();
    let (_, done) = run_with_a_rule(&root, &report_server(), &documents);
    assert_eq!(done.path, documents.join("report.pdf"));
}

#[test]
fn a_file_that_neither_folder_takes_is_published_by_the_next_start() {
    let root = TempDir::new("rule-neither-folder");
    let (out, documents) = (root.0.join("out"), root.0.join("documents"));
    // Links that lead nowhere: they look like free names, and no file can be moved there.
    let (gone, blockers) = (
        root.0.join("gone"),
        [&out, &documents].map(|folder| folder.join("report.pdf")),
    );
    fs::create_dir_all(&gone).unwrap();
    for blocker in &blockers {
        fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        junction(blocker, &gone);
    }
    fs::remove_dir(&gone).unwrap();
    let drive = AnotherDrive::new();
    let (mut job, done) = try_with_a_rule(&root, &report_server(), &documents);
    drop(drive);
    done.unwrap_err();

    for blocker in &blockers {
        fs::remove_dir(blocker).unwrap();
    }
    let app = paths(&root);
    job.state = JobState::Paused;
    let mut store = Store::open(&app.database).unwrap();
    store.save_job(&job).unwrap();
    drop(store);
    let (shown, _) = after_a_start(&app, &job.id);
    let note = shown.error.unwrap();
    assert!(note.contains(documents.to_str().unwrap()), "{note}");
    assert_eq!(shown.state, JobState::Completed);
    assert_eq!(shown.path, out.join("report.pdf"));
    assert_eq!(names(&out), ["report.pdf"]);
    assert_eq!(names(&documents), [""; 0]);
    assert!(crate::recovery::begun_moves(&app).is_empty());
}

/// Publishes `report.pdf` from the work folder of `job` as a download that has just ended does.
fn publish_report(root: &TempDir, job: &Job, rules: Vec<FolderRule>) -> Result<TransferResult> {
    let result = job.work_dir.as_ref().unwrap().join("report.pdf");
    let settings = Settings {
        download_dir: root.0.join("out"),
        folder_rules: rules,
        ..Settings::default()
    };
    let done = TransferResult {
        path: result,
        bytes: 6,
        warning: None,
    };
    publish_result(
        &paths(root),
        job,
        done,
        &settings,
        &TransferControl::default(),
    )
}

/// A job with the finished file `report.pdf` in its work folder.
fn job_with_a_report(root: &TempDir) -> (Job, PathBuf) {
    let (job, _) = job_with_a_work_folder(&root.0, "http://127.0.0.1:9/file.bin".into());
    crate::recovery::prepare_work(&job).unwrap();
    let report = job.work_dir.as_ref().unwrap().join("report.pdf");
    fs::write(&report, b"report").unwrap();
    (job, report)
}

#[test]
fn a_file_that_a_scanner_holds_for_a_moment_reaches_the_folder_of_its_rule() {
    let root = TempDir::new("rule-held");
    let documents = root.0.join("documents");
    let (job, report) = job_with_a_report(&root);
    let scanner = hold_for_a_moment(&report);
    let done = publish_report(&root, &job, vec![rule("", &["pdf"], &documents)]).unwrap();
    scanner.join().unwrap();
    assert_eq!(done.path, documents.join("report.pdf"));
    assert_eq!(done.warning, None);
}

#[test]
fn a_file_that_a_retry_publishes_outside_the_folder_of_its_rule_has_the_note() {
    let root = TempDir::new("rule-note-retry");
    fs::write(root.0.join("blocker"), b"x").unwrap();
    let documents = root.0.join("blocker").join("documents");
    let (job, report) = job_with_a_report(&root);
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&report)
        .unwrap();
    publish_report(&root, &job, vec![rule("", &["pdf"], &documents)]).unwrap_err();
    drop(held);

    let done = crate::recovery::recovered(&paths(&root), &job.id)
        .unwrap()
        .unwrap();
    assert_eq!(done.path, root.0.join("out").join("report.pdf"));
    let note = done.warning.unwrap();
    assert!(note.contains(documents.to_str().unwrap()), "{note}");
}

fn rule_for_type(kind: DownloadKind, destination: &Path) -> FolderRule {
    FolderRule {
        id: format!("{kind:?}"),
        kinds: vec![kind],
        ..rule("", &[], destination)
    }
}

#[test]
fn a_rule_for_a_type_takes_a_download_whose_type_shows_only_when_it_runs() {
    let root = TempDir::new("rule-found-type");
    let server = report_server();
    let (out, files) = (root.0.join("out"), root.0.join("files"));
    let engine = open(&root, vec![rule_for_type(DownloadKind::File, &files)]);
    let place = |directory: Option<PathBuf>| {
        let automatic = AddRequest {
            kind: DownloadKind::Auto,
            directory,
            ..request(server.url("/file.bin"))
        };
        let id = engine.add(automatic).unwrap().remove(0);
        assert_eq!(shown_job(&engine, &id).path.parent().unwrap(), out);
        wait_for_state(&engine, &id, JobState::Completed);
        shown_job(&engine, &id).path
    };
    assert_eq!(place(None), files.join("report.pdf"));
    assert_eq!(place(Some(out.clone())), out.join("report.pdf"));
    engine.shutdown();

    // The other type, for a file that the media tools left.
    let videos = root.0.join("videos");
    let (mut job, _) = job_with_a_report(&root);
    job.request.kind = DownloadKind::Auto;
    record_found_kind(&job, true).unwrap();
    let rules = vec![
        rule_for_type(DownloadKind::File, &files),
        rule_for_type(DownloadKind::Video, &videos),
    ];
    let done = publish_report(&root, &job, rules).unwrap();
    assert_eq!(done.path, videos.join("report.pdf"));
}

/// Runs `job`, whose finished file is in its work folder.
fn run_finished(root: &TempDir, job: &Job, rules: Vec<FolderRule>) -> TransferResult {
    let settings = Settings {
        download_dir: root.0.join("out"),
        folder_rules: rules,
        ..Settings::default()
    };
    let allocation = ConnectionAllocation {
        direct: 1,
        media_fragments: 0,
        usage_modes: UsageModes::default(),
    };
    run_job(
        &paths(root),
        job,
        &|| settings.clone(),
        &TransferControl::default(),
        &NetworkGovernor::new(2),
        allocation,
        &mut |_| {},
    )
    .unwrap_or_else(|error| panic!("{error:#}"))
}

#[test]
fn a_finished_file_without_a_record_of_its_type_reaches_the_folder_of_the_type() {
    let server = report_server();
    let stream = "http://127.0.0.1:9/live.m3u8".to_owned();
    let gone = "http://127.0.0.1:9/file.bin".to_owned();
    for (url, record, folder) in [
        (server.url("/file.bin"), None, "files"),
        (server.url("/file.bin"), Some("\"Vid"), "files"),
        (stream, None, "videos"),
        (gone, None, "out"),
    ] {
        let root = TempDir::new("rule-type-not-recorded");
        let (mut job, _) = job_with_a_report(&root);
        job.request.kind = DownloadKind::Auto;
        job.request.url = url;
        if let Some(cut_off) = record {
            let record = job.work_dir.as_ref().unwrap().join("file.bin");
            fs::write(append_path_suffix(&record, ".ssdownload.kind"), cut_off).unwrap();
        }
        let rules = vec![
            rule_for_type(DownloadKind::File, &root.0.join("files")),
            rule_for_type(DownloadKind::Video, &root.0.join("videos")),
        ];
        let done = run_finished(&root, &job, rules);
        assert_eq!(done.path, root.0.join(folder).join("report.pdf"));
        assert_eq!(fs::read(&done.path).unwrap(), b"report");
    }
}

#[test]
fn the_source_is_asked_for_a_type_only_when_the_folder_depends_on_it() {
    type Change = fn(&mut Job, &mut FolderRule);
    let cases: [(&str, Change, usize); 6] = [
        ("a rule for the type", |_, _| {}, 1),
        ("a playlist", |job, _| job.request.playlist = true, 0),
        (
            "a chosen folder",
            |job, _| job.request.directory = job.path.parent().map(Path::to_path_buf),
            0,
        ),
        (
            "a rule for another host",
            |_, rule| rule.host = "example.com".into(),
            0,
        ),
        (
            "a rule for other names",
            |_, rule| rule.extensions = vec!["zip".into()],
            0,
        ),
        (
            "a rule that names the first folder",
            |job, rule| rule.destination = job.path.parent().unwrap().to_path_buf(),
            0,
        ),
    ];
    for (case, change, asked) in cases {
        let server = report_server();
        let root = TempDir::new("rule-type-asked");
        let (mut job, _) = job_with_a_report(&root);
        job.request.kind = DownloadKind::Auto;
        job.request.url = server.url("/file.bin");
        let mut rule = rule_for_type(DownloadKind::File, &root.0.join("files"));
        change(&mut job, &mut rule);
        run_finished(&root, &job, vec![rule]);
        assert_eq!(server.requests().len(), asked, "{case}");
    }
}

#[test]
fn the_record_of_a_type_is_replaced_whole() {
    let root = TempDir::new("rule-type-record");
    let (job, _) = job_with_a_report(&root);
    record_found_kind(&job, true).unwrap();
    let work = job.work_dir.as_ref().unwrap();
    let record = append_path_suffix(&work.join("file.bin"), ".ssdownload.kind");
    // Another name of the same file shows whether a write goes into it.
    let first = root.0.join("first");
    fs::hard_link(&record, &first).unwrap();
    record_found_kind(&job, false).unwrap();
    assert_ne!(fs::read(&record).unwrap(), fs::read(&first).unwrap());
}

#[test]
fn a_file_paused_on_its_way_to_the_folder_of_its_type_gets_there_when_it_goes_on() {
    let root = TempDir::new("rule-found-type-paused");
    let app = paths(&root);
    let server = report_server();
    let files = root.0.join("files");
    let (mut job, _) = job_with_a_work_folder(&root.0, server.url("/file.bin"));
    job.request.kind = DownloadKind::Auto;
    let settings = Settings {
        download_dir: root.0.join("out"),
        folder_rules: vec![rule_for_type(DownloadKind::File, &files)],
        ..Settings::default()
    };
    let run = |job: &Job, pause: bool| {
        let control = TransferControl::default();
        // The rules are read when the download has ended.
        let settings = || {
            if pause {
                control.pause();
            }
            settings.clone()
        };
        let allocation = ConnectionAllocation {
            direct: 1,
            media_fragments: 0,
            usage_modes: UsageModes::default(),
        };
        run_job(
            &app,
            job,
            &settings,
            &control,
            &NetworkGovernor::new(2),
            allocation,
            &mut |_| {},
        )
    };
    let _drive = AnotherDrive::new();
    run(&job, true).unwrap_err();
    drop(server);

    let mut store = Store::open(&app.database).unwrap();
    settle_move(&app, &mut store, &mut job).unwrap();
    let done = run(&job, false).unwrap_or_else(|error| panic!("{error:#}"));
    assert_eq!(done.path, files.join("report.pdf"));
    assert_eq!(done.warning, None);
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

/// Serves the first MiB at once and the rest slowly. It has no digest files, so the body bytes it
/// sent are those of `file.bin`.
fn slow_server() -> Server {
    let missing = |path: &str| Document {
        path: path.into(),
        status: 404,
        headers: Vec::new(),
        body: Vec::new(),
        unframed: false,
    };
    Server::start(Config {
        size: SIZE,
        burst: 1024 * 1024,
        throttle: Some(128 * 1024),
        documents: vec![missing("/file.bin.sha256"), missing("/SHA256SUMS")],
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

/// Keeps everybody from changing anything in a folder while it lives, as a write-protected disk
/// does.
struct ReadOnly(PathBuf);
impl ReadOnly {
    fn new(folder: &Path) -> Self {
        Self::icacls(folder, "/deny", "*S-1-1-0:(OI)(CI)(WD,AD,WEA,WA,DE,DC)");
        Self(folder.to_path_buf())
    }

    fn icacls(folder: &Path, change: &str, entry: &str) {
        let made = std::process::Command::new("icacls")
            .arg(folder)
            .args([change, entry])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }
}
impl Drop for ReadOnly {
    fn drop(&mut self) {
        Self::icacls(&self.0, "/remove:d", "*S-1-1-0");
    }
}

#[test]
fn a_download_leaves_a_folder_that_cannot_be_written_and_goes_on_in_another_one() {
    let root = TempDir::new("change-folder-read-only");
    let server = slow_server();
    let engine = open(&root, Vec::new());
    let id = paused_with_a_part(&engine, &server);
    let (out, moved) = (root.0.join("out"), root.0.join("moved"));
    // Waits for the run to end: the job is in this folder already.
    change_folder(&engine, &id, &out);
    let old_part = part_of(&shown_job(&engine, &id));

    let read_only = ReadOnly::new(&out);
    engine.change_folder(vec![id.clone()], &moved).unwrap();
    let job = shown_job(&engine, &id);
    assert_eq!(job.path, moved.join("file.bin"));
    assert_eq!(job.request.directory.as_deref(), Some(moved.as_path()));
    // What cannot be deleted stays, and the app says so.
    assert!(old_part.exists());
    assert!(engine.snapshot().warning.is_some());

    let sent = server.body_bytes_sent();
    engine.resume(&id).unwrap();
    wait_for_state(&engine, &id, JobState::Completed);
    let fetched = server.body_bytes_sent() - sent;
    engine.shutdown();
    assert!(fetched < SIZE - 512 * 1024, "{fetched} bytes fetched again");
    assert_eq!(
        crate::test_http::file_sha256(&moved.join("file.bin")),
        crate::test_http::pattern_sha256(1, SIZE)
    );

    // The next start removes it once the folder can be written again.
    drop(read_only);
    after_a_start(&paths(&root), &id);
    assert_eq!(names(&out), [""; 0]);
    assert_eq!(names(&moved), ["file.bin"]);
    assert!(crate::recovery::begun_moves(&paths(&root)).is_empty());
}

#[test]
fn another_name_of_its_folder_leaves_a_download_where_it_is() {
    let root = TempDir::new("change-folder-same");
    let server = slow_server();
    let engine = open(&root, Vec::new());
    let id = paused_with_a_part(&engine, &server);
    let out = root.0.join("out");
    change_folder(&engine, &id, &out);
    let before = shown_job(&engine, &id);
    let part = append_path_suffix(
        &before.work_dir.clone().unwrap().join("file.bin"),
        ".ssdownload.part",
    );
    for name in other_names(&root, &out) {
        engine.change_folder(vec![id.clone()], &name).unwrap();
        assert!(part.exists(), "{}", name.display());
        let job = shown_job(&engine, &id);
        assert_eq!(job.path, before.path, "{}", name.display());
        assert_eq!(job.work_dir, before.work_dir);
        assert_eq!(job.request.directory, Some(name));
    }
    let sent = server.body_bytes_sent();
    engine.resume(&id).unwrap();
    wait_for_state(&engine, &id, JobState::Completed);
    let fetched = server.body_bytes_sent() - sent;
    engine.shutdown();
    assert!(fetched < SIZE - 512 * 1024, "{fetched} bytes fetched again");
    assert_eq!(names(&out), ["file.bin"]);
}

#[test]
fn a_download_whose_folder_is_away_stays_as_it_was() {
    let root = TempDir::new("change-folder-away");
    let server = slow_server();
    let engine = open(&root, Vec::new());
    let id = paused_with_a_part(&engine, &server);
    let (out, moved, away) = (
        root.0.join("out"),
        root.0.join("moved"),
        root.0.join("away"),
    );
    change_folder(&engine, &id, &out);
    let before = shown_job(&engine, &id);

    fs::rename(&out, &away).unwrap();
    let refused = engine.change_folder(vec![id.clone()], &moved);
    fs::rename(&away, &out).unwrap();
    let error = refused.unwrap_err().to_string();
    assert!(error.starts_with("file.bin: "), "{error}");
    let after = shown_job(&engine, &id);
    assert_eq!(after.path, before.path);
    assert_eq!(after.work_dir, before.work_dir);
    assert_eq!(names(&moved), [""; 0]);
    assert!(crate::recovery::begun_moves(&paths(&root)).is_empty());

    let sent = server.body_bytes_sent();
    engine.resume(&id).unwrap();
    wait_for_state(&engine, &id, JobState::Completed);
    let fetched = server.body_bytes_sent() - sent;
    engine.shutdown();
    assert!(fetched < SIZE - 512 * 1024, "{fetched} bytes fetched again");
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

/// A paused job with a part in `out` whose change to the output `to` has begun.
fn begun_change(root: &TempDir, to: &Path) -> (AppPaths, Job, PathBuf) {
    let app = paths(root);
    let (mut job, output) = job_with_a_work_folder(&root.0, "http://127.0.0.1:9/a".into());
    job.state = JobState::Paused;
    let scratch = crate::recovery::prepare_work(&job).unwrap();
    fs::write(append_path_suffix(&scratch, ".ssdownload.part"), b"part").unwrap();
    let mut store = Store::open(&app.database).unwrap();
    store.save_job(&job).unwrap();
    drop(store);
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    crate::recovery::claim(to, &job.id).unwrap();
    crate::recovery::record_move(&app, &job, to, true).unwrap();
    (app, job, output)
}

/// The job as the app shows it after a start, and the warning of that start.
fn after_a_start(app: &AppPaths, id: &str) -> (Job, Option<String>) {
    let engine = Engine::open(app.clone()).unwrap();
    let shown = (shown_job(&engine, id), engine.snapshot().warning);
    engine.shutdown();
    shown
}

fn part_of(job: &Job) -> PathBuf {
    let scratch = job
        .work_dir
        .as_ref()
        .unwrap()
        .join(job.path.file_name().unwrap());
    append_path_suffix(&scratch, ".ssdownload.part")
}

/// Holds the marker of the work folder that belongs to the output `to`, as a scanner does.
fn hold_marker(to: &Path, id: &str) -> File {
    fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(crate::recovery::work_dir(to, id).join(".job"))
        .unwrap()
}

#[test]
fn a_change_to_the_same_folder_deletes_nothing_wherever_it_stops() {
    // Which name of the folder takes no file.
    let protections = [None, Some("out"), Some("link")];
    for (tried, other_share, protected) in [true, false].into_iter().flat_map(|tried| {
        [true, false]
            .into_iter()
            .flat_map(move |share| protections.map(|protected| (tried, share, protected)))
    }) {
        let root = TempDir::new("change-folder-same-crash");
        let link = root.0.join("link");
        fs::create_dir_all(root.0.join("out")).unwrap();
        junction(&link, &root.0.join("out"));
        let _share = other_share.then(|| Share::new(&link));
        let case = format!("tried {tried}, other share {other_share}, protected {protected:?}");
        let to = link.join("file (1).bin");
        let (app, job, output) = begun_change(&root, &to);
        let _protected = protected.map(|name| WriteProtected::new(&[&root.0.join(name)]));
        if tried {
            crate::recovery::relocate(&job, &to, &|| false).unwrap_err();
        }
        let (shown, _) = after_a_start(&app, &job.id);
        assert_eq!(shown.path, output, "{case}");
        assert_eq!(fs::read(part_of(&shown)).unwrap(), b"part", "{case}");
        assert!(!crate::recovery::claim_path(&to).exists(), "{case}");
        assert!(crate::recovery::begun_moves(&app).is_empty(), "{case}");
    }
}

#[test]
fn files_that_moved_to_a_place_that_cannot_be_read_now_are_found_later() {
    for locked in [true, false] {
        let root = TempDir::new("change-folder-unread");
        let (moved, away) = (root.0.join("moved"), root.0.join("away"));
        let to = moved.join("file.bin");
        let (app, job, output) = begun_change(&root, &to);
        crate::recovery::relocate(&job, &to, &|| false).unwrap();

        let held = locked.then(|| hold_marker(&to, &job.id));
        if !locked {
            fs::rename(&moved, &away).unwrap();
        }
        assert!(crate::recovery::settle_move(&app, &mut job.clone()).is_err());
        let (shown, warning) = after_a_start(&app, &job.id);
        assert_eq!(shown.path, output, "{locked}");
        assert!(warning.is_some(), "{locked}");

        drop(held);
        if !locked {
            fs::rename(&away, &moved).unwrap();
        }
        let (shown, _) = after_a_start(&app, &job.id);
        assert_eq!(shown.path, to, "{locked}");
        assert_eq!(fs::read(part_of(&shown)).unwrap(), b"part", "{locked}");
        assert!(crate::recovery::begun_moves(&app).is_empty(), "{locked}");
    }
}

#[test]
fn a_copy_that_can_be_read_again_does_not_replace_what_was_downloaded_meanwhile() {
    let root = TempDir::new("change-folder-old-copy");
    let to = root.0.join("moved").join("file.bin");
    let (app, job, output) = begun_change(&root, &to);
    let drive = AnotherDrive::new();
    crate::recovery::relocate(&job, &to, &|| false).unwrap();
    drop(drive);

    let held = hold_marker(&to, &job.id);
    let (shown, warning) = after_a_start(&app, &job.id);
    drop(held);
    assert_eq!(shown.path, output);
    assert!(warning.is_some());
    fs::write(part_of(&shown), b"part and more").unwrap();

    let (shown, _) = after_a_start(&app, &job.id);
    assert_eq!(shown.path, output);
    assert_eq!(fs::read(part_of(&shown)).unwrap(), b"part and more");
    assert_eq!(names(&root.0.join("moved")), [""; 0]);
    assert!(crate::recovery::begun_moves(&app).is_empty());
}

#[test]
fn a_copy_on_a_drive_that_is_away_is_removed_when_the_drive_is_back() {
    let root = TempDir::new("change-folder-drive-gone");
    let app = paths(&root);
    let (mut job, output) = job_with_a_work_folder(&root.0, "http://127.0.0.1:9/a".into());
    crate::recovery::prepare_work(&job).unwrap();
    let away = ('D'..='Z')
        .map(|letter| PathBuf::from(format!(r"{letter}:\")))
        .find(|drive| !drive.exists())
        .expect("a letter without a drive");
    crate::recovery::record_move(&app, &job, &away.join("file.bin"), false).unwrap();

    // The file was published in the old folder.
    fs::write(&output, b"file").unwrap();
    crate::recovery::acknowledge(&app, &job).unwrap();
    assert!(crate::recovery::begun_moves(&app).contains(&job.id));
    job.state = JobState::Completed;
    let mut store = Store::open(&app.database).unwrap();
    store.save_job(&job).unwrap();
    drop(store);
    after_a_start(&app, &job.id);
    assert!(crate::recovery::begun_moves(&app).contains(&job.id));

    // The same record with a place that is there stands for the drive that is back.
    let back = root.0.join("back");
    let to = back.join("file.bin");
    let copy = crate::recovery::work_dir(&to, &job.id);
    fs::create_dir_all(&copy).unwrap();
    fs::write(copy.join(".job"), format!("arriving {}", job.id)).unwrap();
    fs::write(copy.join("file.bin"), b"fi").unwrap();
    crate::recovery::record_move(&app, &job, &to, false).unwrap();
    after_a_start(&app, &job.id);
    assert_eq!(names(&back), [""; 0]);
    assert!(crate::recovery::begun_moves(&app).is_empty());

    // A job that is removed leaves no record, wherever the drive is.
    crate::recovery::record_move(&app, &job, &away.join("file.bin"), false).unwrap();
    crate::recovery::remove(&app, &job, false).unwrap();
    assert!(crate::recovery::begun_moves(&app).is_empty());
    assert_eq!(fs::read(&output).unwrap(), b"file");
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
