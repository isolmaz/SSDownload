//! The folder of a download: the one its folder rule names, first by the address and again by the
//! final name of the file, and the one the user moves an unfinished download to.

use super::*;

/// The folder of the rule for a download: the highest priority, then the closest host, then a rule
/// that names file types. `name` is the file's name as far as it is known.
pub(super) fn matching_folder(
    rules: &[FolderRule],
    url: &Url,
    kind: DownloadKind,
    name: Option<&str>,
) -> Option<PathBuf> {
    let host = crate::network::canonical_host(url).ok();
    rules
        .iter()
        .filter(|rule| rule.enabled && rule.takes_name(name))
        .filter_map(|rule| {
            let (exact, length) = if rule.host.trim().is_empty() {
                (false, 0)
            } else {
                let host = host.as_deref()?;
                let rule_host = crate::network::canonical_host_name(&rule.host)?;
                let exact = host == rule_host;
                let subdomain = rule.include_subdomains
                    && host
                        .strip_suffix(rule_host.as_str())
                        .is_some_and(|prefix| prefix.ends_with('.'));
                if !exact && !subdomain {
                    return None;
                }
                (exact, rule_host.len())
            };
            let kind_matches =
                rule.kinds.is_empty() || (kind != DownloadKind::Auto && rule.kinds.contains(&kind));
            kind_matches.then_some((
                (
                    rule.priority,
                    exact,
                    length,
                    !rule.extensions.is_empty(),
                    &rule.id,
                ),
                &rule.destination,
            ))
        })
        .max_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(_, destination)| destination.clone())
}

/// The folder a new download goes to when the user chose none. A playlist makes a folder, which
/// has no file type.
pub(super) fn default_folder(settings: &Settings, request: &AddRequest, url: &Url) -> PathBuf {
    let name = request
        .filename
        .clone()
        .or_else(|| transfer::url_file_name(url))
        .filter(|_| !request.playlist);
    matching_folder(&settings.folder_rules, url, request.kind, name.as_deref())
        .unwrap_or_else(|| settings.download_dir.clone())
}

/// Whether `folder` is a full path that does not lead out of itself.
pub(super) fn is_safe_folder(folder: &Path) -> bool {
    folder.is_absolute()
        && !folder
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
}

/// Holds the type that a run of `job` found for a request which leaves it open. A later run can
/// find the file finished, and then nothing else tells it.
fn found_kind_path(job: &Job) -> Option<PathBuf> {
    let output = job.work_dir.as_ref()?.join(job.path.file_name()?);
    Some(append_path_suffix(&output, ".ssdownload.kind"))
}

fn found_kind(job: &Job) -> Option<DownloadKind> {
    serde_json::from_slice(&fs::read(found_kind_path(job)?).ok()?).ok()
}

/// Records what a request that leaves the type open gets: from the media tools a video.
pub(super) fn record_found_kind(job: &Job, use_media: bool) -> Result<()> {
    let kind = if use_media {
        DownloadKind::Video
    } else {
        DownloadKind::File
    };
    match found_kind_path(job) {
        Some(path) => crate::recovery::atomic_write(&path, &serde_json::to_vec(&kind)?),
        None => Ok(()),
    }
}

/// Asks the source of the finished download `job` for its type when the folder of `result` depends
/// on it and no run has recorded it, as with one that version 1.12.1 finished.
pub(super) fn find_missing_kind(
    job: &Job,
    result: &Path,
    settings: &Settings,
    control: &TransferControl,
    network: &NetworkGovernor,
) -> Result<()> {
    let folder = |kind| final_folder(settings, job, result, kind);
    // The answer is one of these two types.
    let depends = || {
        let open = folder(DownloadKind::Auto);
        folder(DownloadKind::File) != open || folder(DownloadKind::Video) != open
    };
    if job.request.kind != DownloadKind::Auto || found_kind(job).is_some() || !depends() {
        return Ok(());
    }
    // Only the media tools record.
    if job.live {
        return record_found_kind(job, true);
    }
    match transfer::prepare_auto(&job.request, control, network) {
        Ok((use_media, _)) => record_found_kind(job, use_media),
        Err(error) if control.stop_requested() => Err(error),
        // The address need not answer any more; the type then stays open.
        Err(_) => Ok(()),
    }
}

/// The type of the finished download `job`, `Auto` when nothing tells it.
fn final_kind(job: &Job) -> DownloadKind {
    match job.request.kind {
        DownloadKind::Auto => found_kind(job).unwrap_or_default(),
        kind => kind,
    }
}

/// Where the finished file `result` of `job` belongs when its final name and its type `kind` lead to
/// another folder than what was known of it when the download began.
fn final_folder(
    settings: &Settings,
    job: &Job,
    result: &Path,
    kind: DownloadKind,
) -> Option<PathBuf> {
    let request = &job.request;
    if request.directory.is_some() || request.playlist {
        return None;
    }
    let url = Url::parse(&request.url).ok()?;
    let folder = |kind: DownloadKind, name: &str| {
        matching_folder(&settings.folder_rules, &url, kind, Some(name))
            .unwrap_or_else(|| settings.download_dir.clone())
    };
    let given = request
        .publish_as
        .as_deref()
        .filter(|name| crate::output::real_extension(Path::new(name)).is_some());
    let last = folder(kind, given.or(result.file_name()?.to_str())?);
    let first = folder(request.kind, job.path.file_name()?.to_str()?);
    if last == first {
        return None;
    }
    // A folder that takes no file is tried, and the file stays with a note.
    let apart = crate::recovery::are_apart(job.path.parent()?, &last);
    apart.unwrap_or(true).then_some(last)
}

/// Publishes the finished `result` of `job`, in the folder its final name and type lead to. When it
/// cannot be put there, it stays in the folder of the job with a note.
pub(super) fn publish_result(
    paths: &AppPaths,
    job: &Job,
    mut result: TransferResult,
    settings: &Settings,
    control: &TransferControl,
) -> Result<TransferResult> {
    let Some(folder) = final_folder(settings, job, &result.path, final_kind(job)) else {
        return crate::recovery::publish(paths, job, result);
    };
    match publish_elsewhere(paths, job, &folder, result.clone(), control) {
        Err(error) if !control.stop_requested() && result.path.exists() => {
            crate::recovery::stay(paths, job)?;
            let note = crate::i18n::ui_format!(
                "Dosya, kuralının klasörüne konamadı ({0}): {error:#}",
                "The file could not be put in the folder of its rule ({0}): {error:#}",
                folder.display(),
                error = error
            );
            result.warning = Some(match result.warning {
                Some(warning) => format!("{warning}; {note}"),
                None => note,
            });
            crate::recovery::publish(paths, job, result)
        }
        published => published,
    }
}

fn publish_elsewhere(
    paths: &AppPaths,
    job: &Job,
    folder: &Path,
    mut result: TransferResult,
    control: &TransferControl,
) -> Result<TransferResult> {
    fs::create_dir_all(folder)?;
    let name = |path: &Path| {
        path.file_name()
            .map(|name| name.to_os_string())
            .context(crate::i18n::ui(
                "Dosya adı eksik",
                "The file name is missing",
            ))
    };
    let desired = folder.join(name(&job.path)?);
    let same_drive = volume_of(&desired).is_some_and(|volume| volume_of(&job.path) == Some(volume));
    #[cfg(test)]
    let same_drive = same_drive && !crate::recovery::tests::is_on_another_drive();
    if same_drive {
        return crate::recovery::publish_in(paths, job, folder, result);
    }
    let to = claim_free_name(&desired, &job.id)?;
    if let Err(error) = crate::recovery::record_move(paths, job, &to, false) {
        let _ = crate::recovery::release(&to, &job.id);
        return Err(error);
    }
    crate::recovery::relocate(job, &to, &|| control.stop_requested())?;
    let mut moved = job.clone();
    crate::recovery::settle_move(paths, &mut moved)?;
    result.path = crate::recovery::work_dir(&to, &job.id).join(name(&result.path)?);
    crate::recovery::publish(paths, &moved, result)
}

/// Claims `desired` for the job `id`, or the first numbered name after it that is free.
fn claim_free_name(desired: &Path, id: &str) -> Result<PathBuf> {
    let mut index = 0;
    loop {
        let path = match index {
            0 => desired.to_path_buf(),
            _ => crate::output::numbered(desired, index),
        };
        index += 1;
        if transfer::has_artifacts(&path) && index < 10_000 {
            continue;
        }
        match crate::recovery::claim(&path, id) {
            Err(error) if crate::recovery::is_taken(&error) && index < 10_000 => {}
            claimed => return claimed.map(|()| path),
        }
    }
}

/// Ends a change of folder that was begun, by what is on the disk, and saves the job there.
/// Returns why something of the job stayed in the place it left.
pub(super) fn settle_move(
    paths: &AppPaths,
    store: &mut Store,
    job: &mut Job,
) -> Result<Option<String>> {
    if !crate::recovery::settle_move(paths, job)? {
        return Ok(None);
    }
    store.save_job(job)?;
    Ok(crate::recovery::end_move(paths, &job.id, Some(&job.path))
        .err()
        .map(|error| leftovers_text(&error)))
}

pub(super) fn leftovers_text(error: &anyhow::Error) -> String {
    crate::i18n::ui_format!(
        "Geçici dosyalar temizlenemedi: {error}",
        "Temporary files could not be cleaned up: {error}",
        error = error
    )
}

/// The change of a job's folder that the actor allowed. The files move on the thread of the
/// caller, because a copy to another drive takes long.
pub(super) struct FolderChange {
    pub(super) job: Job,
    pub(super) to: PathBuf,
    pub(super) control: TransferControl,
}

impl Engine {
    /// Moves downloads that neither run nor are complete to `folder`, with everything they have.
    /// A download that cannot be moved stays as it was and is named in the error.
    pub fn change_folder(&self, ids: Vec<String>, folder: &Path) -> Result<()> {
        if !is_safe_folder(folder) {
            bail!("{}", unsafe_folder_text());
        }
        fs::create_dir_all(folder).with_context(|| {
            crate::i18n::ui_format!(
                "İndirme klasörü oluşturulamadı: {0}",
                "The download folder could not be created: {0}",
                folder.display()
            )
        })?;
        let mut failures = Vec::new();
        for id in ids {
            if let Err(error) = self.change_folder_of(&id, folder) {
                let snapshot = self.snapshot();
                let name = snapshot
                    .jobs
                    .iter()
                    .find(|job| job.id == id)
                    .map_or(id.as_str(), |job| job.name.as_str());
                failures.push(format!("{name}: {error:#}"));
            }
        }
        if !failures.is_empty() {
            bail!(failures.join("\n"));
        }
        Ok(())
    }

    fn change_folder_of(&self, id: &str, folder: &Path) -> Result<()> {
        let change = self.request(|reply| {
            Command::BeginFolderChange(id.to_owned(), folder.to_path_buf(), reply)
        })?;
        let Some(change) = change else {
            return Ok(());
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::recovery::relocate(&change.job, &change.to, &|| change.control.stop_requested())
                .map_err(|error| format!("{error:#}"))
        }))
        .unwrap_or_else(|panic| {
            crate::logging::record_job(
                id,
                crate::logging::Event::panic("job.panic", panic.as_ref()),
            );
            Err(crate::i18n::ui(
                "Çalışma dosyaları yeni klasöre taşınamadı",
                "The work files could not be moved to the new folder",
            )
            .to_owned())
        });
        // A worker's message: the engine takes it while it closes, and waits for it.
        self.ask(|reply| {
            Message::Worker(WorkerEvent::FolderChanged {
                id: id.to_owned(),
                result,
                reply,
            })
        })
    }
}

impl Actor {
    /// Reserves the name of a job in `folder` for `Engine::change_folder`. `None` when the job is
    /// in that folder already, which is from now on the one the user chose for it.
    pub(super) fn begin_folder_change(
        &mut self,
        id: &str,
        folder: &Path,
    ) -> Result<Option<FolderChange>> {
        let job = self
            .jobs
            .get(id)
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        let refreshing = self
            .source_refresh_workers
            .values()
            .any(|active| active.id == id);
        if job.state == JobState::Completed
            || job.remove_requested.is_some()
            || refreshing
            || self.active.contains_key(id)
            || self.moving.contains_key(id)
            || self.browser_transfers.contains_key(id)
            // The parts a browser transfer received are kept under their place.
            || job
                .work_dir
                .as_ref()
                .is_none_or(|work| work.join("browser-transfer").exists())
            || !crate::recovery::withdraw(&self.paths, job)?
        {
            bail!(
                "{}",
                crate::i18n::ui(
                    "Bu işin klasörü şu anda değiştirilemez. Sürüyorsa önce duraklatın.",
                    "The folder of this job cannot be changed now. If it is running, pause it first."
                )
            );
        }
        if let Some(leftovers) = self.settle_move(id)? {
            bail!(leftovers);
        }
        let mut job = self
            .jobs
            .get(id)
            .cloned()
            .context(crate::i18n::ui("İş bulunamadı", "Job not found"))?;
        let parent = job.path.parent().context(crate::i18n::ui(
            "Hedef klasör eksik",
            "The target folder is missing",
        ))?;
        // For a folder that is not there, `relocate` finds out whether files of the job are in it.
        let apart = match crate::recovery::are_apart(parent, folder) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            apart => apart?,
        };
        if !apart {
            job.request.directory = Some(folder.to_path_buf());
            self.store.save_job(&job)?;
            self.jobs.insert(id.into(), job);
            self.publish();
            return Ok(None);
        }
        let name = job.path.file_name().context(crate::i18n::ui(
            "Dosya adı eksik",
            "The file name is missing",
        ))?;
        let to = self.reserve_name(&folder.join(name), id)?;
        if let Err(error) = crate::recovery::record_move(&self.paths, &job, &to, true) {
            let _ = crate::recovery::release(&to, id);
            return Err(error);
        }
        let control = TransferControl::default();
        self.moving.insert(id.into(), control.clone());
        self.publish();
        Ok(Some(FolderChange { job, to, control }))
    }

    /// The files of a job have moved, or not: the job goes on where they are.
    pub(super) fn finish_folder_change(
        &mut self,
        id: &str,
        result: std::result::Result<(), String>,
    ) -> Result<()> {
        self.moving.remove(id);
        let removal = self.jobs.get(id).and_then(|job| job.remove_requested);
        if let Some(delete_file) = removal {
            return self.finish_removals(vec![id.into()], delete_file);
        }
        let settled = self.settle_move(id);
        if let Ok(Some(leftovers)) = &settled {
            self.warning = Some(leftovers.clone());
        }
        self.publish();
        result.map_err(anyhow::Error::msg)?;
        settled?;
        crate::logging::record_job(
            id,
            crate::logging::Event::info("job.folder_changed").outcome(crate::logging::Outcome::Ok),
        );
        Ok(())
    }

    pub(super) fn settle_move(&mut self, id: &str) -> Result<Option<String>> {
        let Some(mut job) = self.jobs.get(id).cloned() else {
            return Ok(None);
        };
        let leftovers = settle_move(&self.paths, &mut self.store, &mut job)?;
        self.jobs.insert(id.into(), job);
        Ok(leftovers)
    }
}

pub(super) fn unsafe_folder_text() -> &'static str {
    crate::i18n::ui(
        "İndirme klasörü güvenli, mutlak bir yol olmalı.",
        "The download folder must be a safe, absolute path.",
    )
}
