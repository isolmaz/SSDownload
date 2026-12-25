//! The program the user has started for each finished file.

use super::*;
use std::{
    ffi::{OsStr, OsString},
    os::windows::io::AsRawHandle,
};

/// Stands for the path of the finished file in the arguments.
const FILE: &str = "{file}";

/// How long the program of one file holds back the start for the next one. A player that stays open
/// must not leave the rest of a playlist without its program.
const TURN: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 60 });

/// The arguments in `line`, split by the rules of a Windows command line.
fn split_arguments(line: &str) -> std::io::Result<Vec<String>> {
    // The first word of a command line is the program, which has rules of its own.
    let line = format!("program {line}\0")
        .encode_utf16()
        .collect::<Vec<_>>();
    let mut count = 0;
    unsafe {
        let words = windows_sys::Win32::UI::Shell::CommandLineToArgvW(line.as_ptr(), &mut count);
        if words.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let arguments = (1..count as usize)
            .map(|index| {
                let word = *words.add(index);
                let length = (0..).take_while(|at| *word.add(*at) != 0).count();
                String::from_utf16_lossy(std::slice::from_raw_parts(word, length))
            })
            .collect();
        windows_sys::Win32::Foundation::LocalFree(words.cast());
        Ok(arguments)
    }
}

/// `argument` with the path of `file` for each placeholder.
fn with_file(argument: &str, file: &Path) -> OsString {
    argument
        .split(FILE)
        .map(OsStr::new)
        .collect::<Vec<_>>()
        .join(file.as_os_str())
}

/// Starts `program` for `file`. Each argument stays one argument, whatever characters the name of
/// the file has.
fn start(program: &Path, arguments: &str, file: &Path) -> std::io::Result<std::process::Child> {
    let mut command = std::process::Command::new(program);
    command.args(
        split_arguments(arguments)?
            .iter()
            .map(|argument| with_file(argument, file)),
    );
    // Not the folder of the download, where a program could pick up a file that was downloaded.
    if let Some(folder) = program.parent() {
        command.current_dir(folder);
    }
    command.spawn()
}

/// Starts the program of the settings for each file that `job` has just completed.
pub(super) fn run_for_finished_files(
    paths: &AppPaths,
    settings: &Settings,
    job: &Job,
    sender: &mpsc::SyncSender<Message>,
) {
    if !settings.file_program.as_os_str().is_empty() {
        let files = crate::recovery::published_files(paths, &job.id, &job.path);
        run_for(settings, files, Some(job.id.clone()), sender);
    }
}

/// Starts the program of the settings, if there is one, for each of `files`, which belong to the
/// job `id` or to none. A playlist can have hundreds, so each waits until the program of the one
/// before has ended or had its `TURN`, on a thread that nothing waits for.
pub(super) fn run_for(
    settings: &Settings,
    files: Vec<PathBuf>,
    id: Option<String>,
    sender: &mpsc::SyncSender<Message>,
) {
    let program = settings.file_program.clone();
    if program.as_os_str().is_empty() {
        return;
    }
    let arguments = settings.file_program_arguments.clone();
    let sender = sender.clone();
    let record = move |event| match &id {
        Some(id) => crate::logging::record_job(id, event),
        None => crate::logging::record(event),
    };
    thread::spawn(move || {
        for file in files {
            let name = crate::logging::file_name(&file);
            match start(&program, &arguments, &file) {
                Ok(running) => {
                    record(
                        crate::logging::Event::info("job.program")
                            .outcome(crate::logging::Outcome::Ok)
                            .detail(format!("started for file={name}")),
                    );
                    unsafe {
                        WaitForSingleObject(running.as_raw_handle(), TURN.as_millis() as u32)
                    };
                }
                Err(error) => {
                    record(
                        crate::logging::Event::warn("job.program")
                            .outcome(crate::logging::Outcome::Failed)
                            .detail(format!("could not be started for file={name}: {error}")),
                    );
                    let message = crate::i18n::ui_format!(
                        "Biten dosyanın programı başlatılamadı ({0}): {error}",
                        "The program for the finished file could not be started ({0}): {error}",
                        file.file_name().unwrap_or_default().to_string_lossy(),
                        error = error
                    );
                    let _ = sender.send(Message::Worker(WorkerEvent::ProgramFailed { message }));
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arguments_are_split_before_the_file_takes_its_place() {
        let file = Path::new(r"C:\a b\{file} c.bin");
        let given = split_arguments(r#"-quick "two words" {file} --file="{file}" "" \"x"#)
            .unwrap()
            .iter()
            .map(|argument| with_file(argument, file))
            .collect::<Vec<_>>();
        assert_eq!(
            given,
            [
                "-quick",
                "two words",
                r"C:\a b\{file} c.bin",
                r"--file=C:\a b\{file} c.bin",
                "",
                "\"x",
            ]
        );
        assert!(split_arguments("").unwrap().is_empty());
    }
}
