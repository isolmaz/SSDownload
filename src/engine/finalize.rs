//! The last step of a published file, the same whichever way it was published: a download that
//! ends, a journal entry read when the app starts or after a failed save, and a synchronization.

use super::*;

/// Puts Windows' mark of a file from the internet on a file the app publishes. A file that cannot
/// be marked is published all the same; the warning that goes with it is returned, and `log` gets
/// the event.
pub(super) fn finalize_file(
    path: &Path,
    source: &str,
    log: impl FnOnce(crate::logging::Event),
) -> Option<String> {
    let error = install::mark_download(path, source).err()?;
    log(
        crate::logging::Event::warn("file.mark_failed").detail(format!(
            "could not apply the Windows download mark: {error:#}"
        )),
    );
    Some(crate::i18n::ui_format!(
        "Windows indirme işareti uygulanamadı: {error:#}",
        "Could not apply the Windows download mark: {error:#}",
        error = error
    ))
}

/// Makes `job` the completed record of its published file. A name the user gave the download
/// after it began (`AddRequest::publish_as`) goes to the file here.
pub(super) fn complete_job(
    paths: &AppPaths,
    job: &mut Job,
    published: TransferResult,
    phase: &str,
) {
    let mut notes = Vec::from_iter(published.warning);
    job.path = published.path;
    if let Some(name) = job.request.publish_as.take() {
        match give_name(paths, &job.id, &job.path, &name) {
            Ok(path) => job.path = path,
            Err(error) => notes.push(format!("{error:#}")),
        }
    }
    if let Some(name) = job.path.file_name().and_then(|value| value.to_str()) {
        job.name = name.to_owned();
    }
    job.downloaded = published.bytes;
    job.total = Some(published.bytes);
    job.ranges = Some(Arc::from([(0, published.bytes)]));
    job.speed = 0;
    job.eta = Some(0);
    job.state = JobState::Completed;
    job.phase = phase.to_owned();
    job.request.forget_session();
    let host = source_host_of(job);
    notes.extend(finalize_file(&job.path, &job.request.url, |event| {
        crate::logging::record_job(&job.id, event.host(host))
    }));
    job.error = (!notes.is_empty()).then(|| notes.join("; "));
}

/// Renames a published file to `name` and points its journal at it. A file that has the name is
/// kept and the published one is numbered; a name without an extension gets the file's own.
fn give_name(paths: &AppPaths, id: &str, path: &Path, name: &str) -> Result<PathBuf> {
    let mut target = path.with_file_name(safe_filename(name, id));
    if path.is_dir() {
        target = crate::output::without_real_extension(&target);
    } else if crate::output::real_extension(&target).is_none() {
        if let Some(extension) = crate::output::real_extension(path) {
            target = append_path_suffix(&target, &format!(".{extension}"));
        }
    }
    if target == path {
        return Ok(target);
    }
    let renamed = crate::output::publish(path, &target).context(crate::i18n::ui(
        "Dosya yeniden adlandırılamadı",
        "The file could not be renamed",
    ))?;
    if let Err(error) = crate::recovery::retarget(paths, id, &renamed) {
        let _ = move_file(&renamed, path, false);
        return Err(error);
    }
    // The publication reserved the earlier name; the journal no longer leads to it.
    let _ = crate::recovery::release(path, id);
    Ok(renamed)
}
