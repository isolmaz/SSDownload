"use strict";

// Browser-transfer control is deliberately separate from discovery/background.js.
// Only an extension UI can authorize a run; page scripts never receive a writable
// postMessage or network endpoint.
(function installBrowserRelay() {
  const relayApi = globalThis.browser || chrome;
  const relayPromiseApi = typeof globalThis.browser !== "undefined";
  const { t } = SSDownloadI18n;
  const RELAY_HOST = "com.ssdownload.desktop";
  const CONTROL_CHANNEL = "ssdownload-relay-control";
  const INTERNAL_CHANNEL = "ssdownload-relay-internal";
  const MAX_CHUNK_BYTES = 512 * 1024;
  const MAX_NATIVE_FRAME_BYTES = 1024 * 1024;
  const MAX_NATIVE_QUEUE_BYTES = 8 * 1024 * 1024;
  // The desktop may first have to wait for a slow disk; a host that is silent for longer than
  // this will not answer any more.
  const NATIVE_REPLY_LIMIT = 120000;
  // These take as long as the file needs: the desktop hashes a whole stream, or merges and
  // verifies the file. No limit ends them. A host that is gone is noticed by its closed port, and
  // a desktop that is gone by the host's answer.
  const UNLIMITED_OPERATIONS = new Set(["seal_stream", "finish"]);
  const nativeEncoder = new TextEncoder();
  const MAX_CHECKPOINT_BYTES = 4096;
  const MAX_SAVED_BYTES = 512 * 1024;
  const AUTO_RESUME_ALARM = "ssdownload-browser-transfer-resume";
  const AUTO_RESUME_DELAY_MINUTES = 0.5;
  const jobs = new Map();
  let nativePort = null;
  let resumeTimer = null;
  let resumeTask = null;
  let nativeCurrent = null;
  let nativeQueueBytes = 0;
  const nativeQueue = [];

  function call(target, method, ...args) {
    if (relayPromiseApi) return target[method](...args);
    return new Promise((resolve, reject) => target[method](...args, value => {
      const error = relayApi.runtime.lastError;
      if (error) reject(new Error(error.message)); else resolve(value);
    }));
  }

  function uuid(value) { return typeof value === "string" && /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(value); }
  function safeDocument(value) { return typeof value === "string" && value.length > 0 && value.length <= 128; }
  function nativeError(error) {
    const message = String(error?.message || error || t("relayUnknownNativeError"));
    // Chrome's "Access to the specified native messaging host is forbidden." also contains
    // the not-found wording, so a refused extension identity is recognised first.
    if (/forbidden/i.test(message)) return t("relayNativeForbidden");
    if (/native messaging host.*not found|specified native messaging host|no such native application/i.test(message)) return t("relayNativeMissing");
    return t("relayNativeDisconnected", message);
  }

  // Relay progress reaches the session log through the same bounded relay module the
  // rest of the background uses; a host that did not load it stays silent.
  function relayStage(stage, state, options = {}) {
    try {
      const request = state?.request || {};
      let host = null;
      try { host = new URL(request.page_url || request.url || "").hostname; } catch (_) { host = null; }
      globalThis.SSDownloadEvents?.log?.("ext.relay.stage", {
        level: options.level || "info",
        outcome: options.outcome || (stage === "failed" ? "failed" : "ok"),
        code: options.code || null,
        host,
        job: state?.jobId,
        detail: options.reason ? `${stage} ${options.reason}` : stage
      });
    } catch (_) {}
  }

  function pauseAfterNativeDisconnect(failure) {
    const reason = t("relayPausedNativeDisconnect", failure.message).slice(0, 500);
    for (const state of jobs.values()) {
      if (state.paused || state.stopping) continue;
      pauseWithoutHost(state, reason).catch(error => {
        state.stopping = true;
        state.autoResume = false;
        state.reason = t("relayStopUnverified", String(error?.message || error)).slice(0, 500);
        saveJobs().catch(() => {});
      });
    }
  }

  function resetPort(error) {
    const failure = new Error(nativeError(error));
    const previous = nativePort;
    nativePort = null;
    if (previous) { try { previous.disconnect(); } catch (_) {} }
    if (nativeCurrent) { clearTimeout(nativeCurrent.deadline); nativeCurrent.reject(failure); nativeCurrent = null; }
    while (nativeQueue.length) nativeQueue.shift().reject(failure);
    nativeQueueBytes = 0;
    pauseAfterNativeDisconnect(failure);
  }

  function connectPort() {
    if (nativePort) return nativePort;
    try {
      const port = relayApi.runtime.connectNative(RELAY_HOST);
      nativePort = port;
      port.onMessage.addListener(response => {
        if (nativePort !== port) return;
        const current = nativeCurrent;
        nativeCurrent = null;
        if (!current) { resetPort(new Error(t("relayUnexpectedNativeReply"))); return; }
        clearTimeout(current.deadline);
        nativeQueueBytes -= current.bytes;
        if (!response || typeof response.ok !== "boolean") current.reject(new Error(t("nativeInvalidReply")));
        else current.resolve(response);
        drainNative();
      });
      port.onDisconnect.addListener(() => {
        if (nativePort !== port) return;
        const error = relayApi.runtime.lastError;
        resetPort(new Error(error?.message || t("relayNativeHostClosed")));
      });
      return port;
    } catch (error) { throw new Error(nativeError(error)); }
  }

  function drainNative() {
    if (nativeCurrent || !nativeQueue.length) return;
    const next = nativeQueue.shift();
    try {
      nativeCurrent = next;
      connectPort().postMessage(next.message);
      if (!UNLIMITED_OPERATIONS.has(next.message.action.command?.operation)) {
        next.deadline = setTimeout(() => resetPort(new Error(t("relayNativeNoReply"))), NATIVE_REPLY_LIMIT);
      }
    } catch (error) {
      nativeCurrent = null;
      nativeQueueBytes -= next.bytes;
      next.reject(error);
      resetPort(error);
    }
  }

  function persistentNative(action) {
    return new Promise((resolve, reject) => {
      const message = { version: 2, action };
      const bytes = nativeEncoder.encode(JSON.stringify(message)).byteLength + 4;
      if (bytes > MAX_NATIVE_FRAME_BYTES) {
        reject(new Error(t("relayMessageTooLarge")));
        return;
      }
      if (nativeQueue.length + (nativeCurrent ? 1 : 0) >= 64 || nativeQueueBytes + bytes > MAX_NATIVE_QUEUE_BYTES) {
        reject(new Error(t("relayQueueFull")));
        return;
      }
      nativeQueueBytes += bytes;
      nativeQueue.push({ message, bytes, resolve, reject });
      drainNative();
    });
  }

  async function transferCommand(command) {
    const response = await persistentNative({ type: "browser_transfer", command });
    if (!response.ok) throw new Error(String(response.message || t("relayRefused")));
    const transfer = response.result?.browser_transfer;
    if (!transfer || transfer.job_id !== command.id || transfer.max_chunk_bytes !== MAX_CHUNK_BYTES || !Array.isArray(transfer.streams)) {
      throw new Error(t("relayReplyIncompatible"));
    }
    return transfer;
  }

  function savedJob(value) {
    const requestIds = value?.requestIds;
    return value && uuid(value.jobId) && safeDocument(value.documentId) && Number.isInteger(value.tabId) && value.tabId >= 0
      && Number.isInteger(value.frameId) && value.frameId >= 0 && typeof value.token === "string" && value.token.length === 64
      && Number.isSafeInteger(value.generation) && value.generation > 0
      && (requestIds === undefined || Array.isArray(requestIds) && requestIds.length <= 64
        && requestIds.every(validRequestId) && new Set(requestIds).size === requestIds.length)
      && typeof value.runToken === "string" && value.runToken.length >= 32 && value.runToken.length <= 128;
  }

  const ready = (async () => {
    try {
      const saved = await call(relayApi.storage.session, "get", { browserRelayJobs: [] });
      let interrupted = false;
      for (const value of Array.isArray(saved.browserRelayJobs) ? saved.browserRelayJobs.slice(-8) : []) if (savedJob(value)) {
        value.requestIds ??= [];
        value.requestOps = Promise.resolve();
        if (!value.paused) {
          value.stopping = true;
          value.autoResume = false;
          value.reason = t("relayRestartedStopping");
          interrupted = true;
        }
        jobs.set(value.jobId, value);
      }
      if (interrupted) {
        await saveJobs().catch(() => {});
        queueMicrotask(() => reconcileInterruptedRelays().catch(() => {}));
      }
      scheduleAutomaticResume();
    } catch (_) {}
  })();

  async function saveJobs() {
    const values = Array.from(jobs.values()).slice(-8).map(({request, requestOps, ...value}) => ({...value, request}));
    if (JSON.stringify(values).length > MAX_SAVED_BYTES) throw new Error(t("relayResumeRecordTooLarge"));
    await call(relayApi.storage.session, "set", { browserRelayJobs: values });
    closeIdlePort();
  }

  // The persistent port keeps the service worker and a native host process alive; once no job
  // runs and nothing is queued or in flight it has no purpose. The next command reconnects, and
  // a port that is closed here never reports a disconnect to resetPort.
  function closeIdlePort() {
    if (!nativePort || [...jobs.values()].some(state => !state.paused) || nativeCurrent || nativeQueue.length) return;
    const port = nativePort;
    nativePort = null;
    try { port.disconnect(); } catch (_) {}
  }

  function transferJobs(capabilities) {
    return Array.isArray(capabilities?.result?.capabilities?.source_refresh_jobs)
      ? capabilities.result.capabilities.source_refresh_jobs
      : Array.isArray(capabilities?.capabilities?.source_refresh_jobs) ? capabilities.capabilities.source_refresh_jobs : [];
  }

  function samePage(expected, actual) {
    try { const a = new URL(expected), b = new URL(actual); return a.origin === b.origin && a.pathname === b.pathname && a.search === b.search; }
    catch (_) { return false; }
  }

  async function sendFrame(state, message) {
    const options = { frameId: state.frameId };
    if (state.documentId) options.documentId = state.documentId;
    return call(relayApi.tabs, "sendMessage", state.tabId, message, options);
  }

  function policyPaused(reason) {
    const text = String(reason || "");
    // Current desktops tag the stop with SSD-TRF-013 (code first, localized
    // sentence after); older builds sent only the sentence, in the desktop's language
    // (Turkish or English: src/error_codes.rs TRF_013). Both count.
    return globalThis.SSDownloadErrorCodes?.splitCode?.(text)?.code === "SSD-TRF-013"
      || /kuyruk kotası, zaman veya eşzamanlılık sınırında durduruldu|queue quota, time, or concurrency limit/i.test(text);
  }

  function scheduleAutomaticResume() {
    if (![...jobs.values()].some(state => state.paused && state.autoResume)) return;
    try { relayApi.alarms?.create(AUTO_RESUME_ALARM, { delayInMinutes: AUTO_RESUME_DELAY_MINUTES }); } catch (_) {}
    if (resumeTimer === null && typeof setTimeout === "function") {
      resumeTimer = setTimeout(() => {
        resumeTimer = null;
        retryAutomaticTransfers().catch(() => {});
      }, 1000);
    }
  }

  async function resumeAutomatically(state) {
    let frame;
    try {
      const tab = await call(relayApi.tabs, "get", state.tabId);
      const frames = await call(relayApi.webNavigation, "getAllFrames", { tabId: state.tabId });
      frame = frames?.find(value => value.frameId === state.frameId);
      if (!tab || !frame || (frame.documentId && frame.documentId !== state.documentId) || !/^https?:/.test(frame.url || "")) {
        throw new Error(t("relaySourceFrameChanged"));
      }
    } catch (error) {
      state.autoResume = false;
      state.reason = String(error?.message || error).slice(0, 500);
      return;
    }

    let transfer;
    try {
      transfer = await transferCommand({ operation: "begin", id: state.jobId, total: null, etag: null, restart: false });
    } catch (error) {
      const reason = String(error?.message || error);
      // A refusal ends the job's automatic resumption. Current desktops tag it with SSD-TRF-014
      // (code first, the sentence in the desktop's language after); older builds sent only the
      // sentence, in Turkish or English. Both count.
      if (globalThis.SSDownloadErrorCodes?.splitCode?.(reason)?.code === "SSD-TRF-014"
        || /İş bulunamadı|ayrılamaz|yetkilendirilmeli|Deneysel tarayıcı aktarımı|Job not found|cannot be set aside|must be authorized|Experimental browser transfer/i.test(reason)) {
        jobs.delete(state.jobId);
      } else {
        state.reason = reason.slice(0, 500);
      }
      return;
    }
    if (jobs.get(state.jobId) !== state) {
      await transferCommand({ operation: "pause", id: state.jobId, token: transfer.token }).catch(() => {});
      return;
    }
    const identity = transfer.request?.source_identity;
    const matches = typeof transfer.token === "string" && transfer.token.length === 64
      && Number.isSafeInteger(transfer.sender_generation) && transfer.sender_generation > 0
      && transfer.request && typeof transfer.request.url === "string"
      && (identity
        ? Number(identity.frame_id) === state.frameId && (!identity.document_id || identity.document_id === state.documentId)
          && (!identity.page_url || samePage(identity.page_url, frame.url))
        : !transfer.request.page_url || samePage(transfer.request.page_url, frame.url));
    if (!matches) {
      await transferCommand({ operation: "pause", id: state.jobId, token: transfer.token }).catch(() => {});
      state.autoResume = false;
      state.reason = t("relayResumedJobMismatch");
      return;
    }
    state.token = transfer.token;
    state.generation = transfer.sender_generation;
    state.requestIds = [];
    state.requestOps = Promise.resolve();
    state.runToken = crypto.randomUUID();
    state.request = transfer.request;
    state.paused = false;
    state.autoResume = false;
    state.reason = "";
    state.startedAt = Date.now();
    try {
      await saveJobs();
      const accepted = await sendFrame(state, { channel: INTERNAL_CHANNEL, command: "start", jobId: state.jobId,
        token: state.token, runToken: state.runToken, documentId: state.documentId, request: state.request, streams: transfer.streams });
      if (!accepted?.ok) throw new Error(String(accepted?.error || t("relaySourceRejected")));
      relayStage("resume", state);
    } catch (error) {
      const reason = t("relaySourceUnreachable", String(error?.message || error));
      try {
        await pauseState(state, reason);
      } catch (stopError) {
        state.stopping = true;
        state.autoResume = false;
        state.reason = t("relayStopUnverified", String(stopError?.message || stopError)).slice(0, 500);
        await saveJobs().catch(() => {});
      }
    }
  }

  async function retryAutomaticTransfers() {
    if (resumeTask) return resumeTask;
    resumeTask = (async () => {
      await ready;
      for (const state of [...jobs.values()]) if (state.paused && state.autoResume) await resumeAutomatically(state);
      await saveJobs().catch(() => {});
      scheduleAutomaticResume();
    })().finally(() => { resumeTask = null; });
    return resumeTask;
  }

  async function abortContent(state, reason) {
    state.stopping = true;
    const settled = await sendFrame(state, {
      channel: INTERNAL_CHANNEL, command: "abort", jobId: state.jobId, runToken: state.runToken, reason
    });
    if (!settled?.ok && !settled?.settled) throw new Error(String(settled?.error || t("relayAbortUnconfirmed")));
  }

  async function endTrackedRequests(state) {
    await drainRequestOperations(state);
    for (const requestId of [...(state.requestIds || [])]) {
      await transferCommand({ operation: "end_request", id: state.jobId, token: state.token,
        generation: state.generation, request_id: requestId });
      state.requestIds = state.requestIds.filter(value => value !== requestId);
      // The desktop takes the end of an ended request again, so an older saved record is safe.
      await saveJobs().catch(() => {});
    }
  }

  async function recordPause(state, reason, automatic = false) {
    state.paused = true;
    state.stopping = false;
    state.autoResume = automatic;
    state.reason = String(reason || t("relayPaused")).slice(0, 500);
    await saveJobs().catch(() => {});
    relayStage("pause", state, { level: automatic ? "warn" : "info", outcome: automatic ? "retry" : "ok", reason: state.reason });
    if (automatic) scheduleAutomaticResume();
  }

  async function abortAndPause(state, reason) {
    if (!state || state.paused) return;
    await abortContent(state, reason);
    await endTrackedRequests(state);
    await transferCommand({ operation: "pause", id: state.jobId, token: state.token });
    await recordPause(state, reason);
  }

  // For a page that has stopped and ended its requests. The desktop ends a transfer by itself when
  // it refuses one of its commands or when its host is gone, and then refuses the pause.
  async function settlePause(state, reason, automatic = false) {
    await transferCommand({ operation: "pause", id: state.jobId, token: state.token }).catch(() => {});
    await recordPause(state, reason, automatic);
  }

  async function pauseWithoutHost(state, reason) {
    await abortContent(state, reason);
    await endTrackedRequests(state);
    await settlePause(state, reason);
  }

  async function pauseState(state, reason) {
    await abortAndPause(state, reason);
  }

  async function reconcileInterruptedRelays() {
    for (const state of jobs.values()) {
      if (state.paused || !state.stopping) continue;
      try {
        await pauseWithoutHost(state, state.reason || t("relayRestarted"));
      } catch (error) {
        state.stopping = true;
        state.reason = t("relayStopUnverified", String(error?.message || error)).slice(0, 500);
        await saveJobs().catch(() => {});
      }
    }
  }

  async function startRelay(message) {
    await ready;
    const tabId = Number(message.tabId), frameId = Number(message.frameId);
    if (!uuid(message.jobId) || !Number.isInteger(tabId) || tabId < 0 || !Number.isInteger(frameId) || frameId < 0 || !safeDocument(message.documentId)) {
      throw new Error(t("relayTargetInvalid"));
    }
    const tab = await call(relayApi.tabs, "get", tabId);
    if (!tab || typeof tab.url !== "string" || !/^https?:/.test(tab.url)) throw new Error(t("relayTabClosed"));

    const frames = await call(relayApi.webNavigation, "getAllFrames", {tabId});
    const frame = frames?.find(value => value.frameId === frameId);
    if (!frame || (frame.documentId && frame.documentId !== message.documentId) || !/^https?:/.test(frame.url || "")) throw new Error(t("relaySourceFrameChanged"));

    const previous = jobs.get(message.jobId);
    if (!previous && jobs.size >= 8) throw new Error(t("relayTooManyJobs"));
    const sameBinding = previous && previous.tabId === tabId && previous.frameId === frameId && previous.documentId === message.documentId;
    const capabilities = await persistentNative({ type: "capabilities" });
    if (!capabilities.ok) throw new Error(String(capabilities.message || t("relayCapabilitiesUnreadable")));
    const authorized = transferJobs(capabilities).some(job => job?.id === message.jobId);
    if (!authorized && !sameBinding) throw new Error(t("relayJobNotAuthorized"));

    if (previous && !previous.paused) await pauseState(previous, t("relayReplacedByNewRequest"));
    const transfer = await transferCommand({ operation: "begin", id: message.jobId, total: null, etag: null, restart: message.restart === true });
    if (typeof transfer.token !== "string" || transfer.token.length !== 64
        || !Number.isSafeInteger(transfer.sender_generation) || transfer.sender_generation <= 0
        || !transfer.request || typeof transfer.request.url !== "string") {
      throw new Error(t("relayGrantMissing"));
    }
    const identity = transfer.request.source_identity;
    const matches = identity
      ? Number(identity.frame_id) === frameId && (!identity.document_id || identity.document_id === message.documentId)
        && (!identity.page_url || samePage(identity.page_url, frame.url))
      : !transfer.request.page_url || samePage(transfer.request.page_url, frame.url);
    if (!matches) {
      await transferCommand({operation:"pause",id:message.jobId,token:transfer.token}).catch(()=>{});
      throw new Error(t("relayAuthorizedJobMismatch"));
    }
    const state = {
      jobId: message.jobId, tabId, frameId, documentId: message.documentId,
      token: transfer.token, generation: transfer.sender_generation, runToken: crypto.randomUUID(), request: transfer.request,
      requestIds: [], requestOps: Promise.resolve(), paused: false, autoResume: false, reason: "", startedAt: Date.now()
    };
    jobs.set(state.jobId, state);
    try {
      await saveJobs();
      const accepted = await sendFrame(state, { channel: INTERNAL_CHANNEL, command: "start", jobId: state.jobId,
        token: state.token, runToken: state.runToken, documentId: state.documentId, request: state.request, streams: transfer.streams });
      if (!accepted?.ok) throw new Error(String(accepted?.error || t("relaySourceRejected")));
      relayStage("start", state);
    } catch (error) {
      relayStage("failed", state, { level: "warn", outcome: "failed", code: "SSD-EXT-007", reason: String(error?.message || error) });
      await pauseState(state, t("relaySourceUnreachable", error.message));
      throw error;
    }
    return { ok: true, jobId: state.jobId, state: "running", sourceRequired: true, popupRequired: false };
  }

  function validRequestId(value) {
    return typeof value === "string" && /^relay-[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(value);
  }

  function queueRequestOperation(state, operation) {
    const task = (state.requestOps || Promise.resolve()).catch(() => {}).then(operation);
    state.requestOps = task;
    return task;
  }

  async function drainRequestOperations(state) {
    await (state.requestOps || Promise.resolve()).catch(() => {});
  }

  function assertContent(message, sender, allowStopping = false) {
    const state = jobs.get(message.jobId);
    if (!state || state.paused || (!allowStopping && state.stopping) || message.runToken !== state.runToken || message.token !== state.token || message.documentId !== state.documentId
        || sender.tab?.id !== state.tabId || Number(sender.frameId || 0) !== state.frameId
        || (sender.documentId && sender.documentId !== state.documentId)) throw new Error(t("relaySenderInvalid"));
    return state;
  }

  async function contentControl(message, sender) {
    await ready;
    const state = assertContent(message, sender, message.command === "end_request");
    switch (message.command) {
      case "open": {
        if (!Number.isInteger(message.streamId) || message.streamId <= 0 || message.streamId > 63) throw new Error(t("relayStreamIdInvalid"));
        return transferCommand({ operation: "open_stream", id: state.jobId, token: state.token, stream_id: message.streamId,
          role: message.role, format_id: message.formatId ?? null, language: message.language ?? null,
          total: Number.isSafeInteger(message.total) && message.total >= 0 ? message.total : null,
          etag: typeof message.etag === "string" ? message.etag : null });
      }
      case "chunk": {
        const checkpointText = JSON.stringify(message.clientCheckpoint ?? null);
        if (!Number.isInteger(message.streamId) || message.streamId <= 0 || !Number.isSafeInteger(message.sequence) || message.sequence < 0
            || !Number.isSafeInteger(message.offset) || message.offset < 0 || typeof message.data !== "string"
            || message.data.length > Math.ceil(MAX_CHUNK_BYTES / 3) * 4 || !/^[a-f0-9]{64}$/.test(message.sha256)
            || checkpointText.length > MAX_CHECKPOINT_BYTES) throw new Error(t("relayChunkInvalid"));
        return transferCommand({ operation: "chunk", id: state.jobId, token: state.token, stream_id: message.streamId,
          sequence: message.sequence, offset: message.offset, data: message.data, sha256: message.sha256,
          client_checkpoint: message.clientCheckpoint ?? null });
      }
      case "seal":
        if (!Number.isInteger(message.streamId) || message.streamId <= 0 || !/^[a-f0-9]{64}$/.test(message.sha256)) throw new Error(t("relaySealInvalid"));
        return transferCommand({ operation: "seal_stream", id: state.jobId, token: state.token, stream_id: message.streamId, sha256: message.sha256 });
      case "status": return transferCommand({ operation: "status", id: state.jobId, token: state.token });
      case "begin_request": {
        if (!validRequestId(message.requestId)) throw new Error(t("relayRequestIdInvalid"));
        return queueRequestOperation(state, async () => {
          if (state.stopping || state.paused || jobs.get(state.jobId) !== state) throw new Error(t("relayStopping"));
          if (!(state.requestIds || []).includes(message.requestId)) {
            if ((state.requestIds || []).length >= 64) throw new Error(t("relayPermitLimit"));
            // Persist intent before native dispatch: a lost Begin response must still be
            // reconciled by this exact ID rather than risking an untracked grant.
            state.requestIds = [...(state.requestIds || []), message.requestId];
            await saveJobs();
            if (state.stopping || state.paused || jobs.get(state.jobId) !== state) throw new Error(t("relayStopping"));
          }
          const result = await transferCommand({ operation: "begin_request", id: state.jobId, token: state.token,
            generation: state.generation, request_id: message.requestId });
          if (result.request_granted === false) {
            state.requestIds = state.requestIds.filter(value => value !== message.requestId);
            await saveJobs();
          }
          return result;
        });
      }
      case "end_request": {
        if (!validRequestId(message.requestId)) throw new Error(t("relayRequestIdInvalid"));
        return queueRequestOperation(state, async () => {
          const result = await transferCommand({ operation: "end_request", id: state.jobId, token: state.token,
            generation: state.generation, request_id: message.requestId });
          if ((state.requestIds || []).includes(message.requestId)) {
            state.requestIds = state.requestIds.filter(value => value !== message.requestId);
            await saveJobs();
          }
          return result;
        });
      }
      case "finish": {
        state.stopping = true;
        await endTrackedRequests(state);
        let result;
        try {
          result = await transferCommand({ operation: "finish", id: state.jobId, token: state.token, source_duration: message.sourceDuration ?? null });
        } catch (error) {
          // The page has nothing left to send, and the desktop ends a transfer whose finish it
          // refuses or whose host is gone.
          const reason = String(error?.message || error);
          await recordPause(state, reason, policyPaused(reason));
          throw error;
        }
        jobs.delete(state.jobId); await saveJobs(); relayStage("complete", state); return result;
      }
      case "failed": {
        // The content worker sends this only after its fetch/reader finally blocks have
        // cancelled or consumed every body and ended their exact permits.
        const reason = String(message.error || t("relayPageTransferFailed"));
        state.stopping = true;
        await endTrackedRequests(state);
        await settlePause(state, reason, policyPaused(reason));
        return { job_id: state.jobId, paused: true, automatic_resume: state.autoResume === true };
      }
      default: throw new Error(t("relayUnknownInternalCommand"));
    }
  }

  async function uiControl(message, sender) {
    await ready;
    if (sender.id !== relayApi.runtime.id || typeof sender.url !== "string" || !sender.url.startsWith(relayApi.runtime.getURL(""))) {
      throw new Error(t("relayUiOnly"));
    }
    if (message.command === "start") return startRelay(message).finally(closeIdlePort);
    if (message.command === "status") {
      const state = jobs.get(message.jobId);
      return state ? {ok:true,jobId:state.jobId,state:state.paused?"paused":"running",reason:state.reason,automaticResume:state.autoResume===true,popupRequired:false,sourceRequired:true} : {ok:true,state:"inactive"};
    }
    if (message.command === "pause" || message.command === "cancel") {
      const state = jobs.get(message.jobId);
      if (!state) return {ok:true,state:"inactive"};
      // The desktop holds no transfer of a paused job, so there is nothing to stop there.
      if (state.paused) {
        state.autoResume = false;
        state.reason = message.command === "cancel" ? t("relayUserCancelled") : t("relayUserPaused");
        if (message.command === "cancel") jobs.delete(state.jobId);
        await saveJobs();
        if (message.command === "cancel") relayStage("cancel", state, { reason: state.reason });
        return {ok:true,state:message.command === "cancel" ? "cancelled" : "paused"};
      }
      if (message.command === "cancel") {
        await abortContent(state, t("relayUserCancelled"));
        await endTrackedRequests(state);
        await transferCommand({operation:"cancel",id:state.jobId,token:state.token});
        jobs.delete(state.jobId); await saveJobs();
        relayStage("cancel", state, { reason: t("relayUserCancelled") });
        return {ok:true,state:"cancelled"};
      }
      await pauseState(state,t("relayUserPaused"));
      return {ok:true,state:"paused"};
    }
    throw new Error(t("relayUnknownCommand"));
  }

  relayApi.runtime.onMessage.addListener((message, sender, sendResponse) => {
    if (!message || (message.channel !== CONTROL_CHANNEL && message.channel !== INTERNAL_CHANNEL)) return false;
    const task = message.channel === CONTROL_CHANNEL ? uiControl(message, sender) : contentControl(message, sender);
    Promise.resolve(task).then(sendResponse, error => sendResponse({ error: String(error?.message || error) }));
    return true;
  });

  relayApi.alarms?.onAlarm?.addListener(alarm => {
    if (alarm?.name === AUTO_RESUME_ALARM) retryAutomaticTransfers().catch(() => {});
  });

  async function terminateClosedTab(state, reason) {
    // Chrome destroys every frame and its fetch contexts before tabs.onRemoved fires.
    // Unlike native/service-worker death, this is browser-confirmed request termination.
    state.stopping = true;
    await endTrackedRequests(state);
    await settlePause(state, reason);
  }

  function tabJobs(tabId) { return [...jobs.values()].filter(state => state.tabId === tabId); }

  // Whether the job's frame shows another document or is gone. An unavailable frame query
  // proves nothing about live fetches.
  async function documentGone(state) {
    try {
      const list = await call(relayApi.webNavigation, "getAllFrames", { tabId: state.tabId });
      return Array.isArray(list) && !list.some(frame => frame.frameId === state.frameId
        && (!frame.documentId || frame.documentId === state.documentId));
    } catch (_) { return false; }
  }

  function invalidateBindings(states, reason, closed = false) {
    let removed = false;
    for (const state of states) {
      if (state.paused) {
        jobs.delete(state.jobId);
        removed = true;
      } else if (closed) {
        terminateClosedTab(state, reason).catch(error => {
          state.stopping = true;
          state.autoResume = false;
          state.reason = t("relayTabClosedPermitsFailed", String(error?.message || error)).slice(0, 500);
          saveJobs().catch(() => {});
        });
      } else {
        pauseState(state, reason).catch(async error => {
          // The navigation pause failed; record it and settle the record instead of
          // leaving a permanently "running" run the eight-job cap can never reclaim.
          relayStage("failed", state, { level: "warn", outcome: "failed", code: "SSD-EXT-007", reason: String(error?.message || error) });
          state.stopping = true;
          state.autoResume = false;
          state.reason = t("relayStopUnverified", String(error?.message || error)).slice(0, 500);
          // While the recorded document is still the one this tab shows, the record
          // stays pausable and cancelable: a retry reaches the same frame. Once the
          // document has moved on no frame round-trip can ever settle it, so the
          // desktop permit is revoked without the page and the record is released.
          if (!await documentGone(state)) { await saveJobs().catch(() => {}); return; }
          try {
            await endTrackedRequests(state);
            await settlePause(state, reason);
            if (jobs.get(state.jobId) === state) jobs.delete(state.jobId);
            await saveJobs();
          } catch (stopError) {
            state.reason = t("relayDocumentClosedPermitsFailed", String(stopError?.message || stopError)).slice(0, 500);
            await saveJobs().catch(() => {});
          }
        });
      }
    }
    if (removed) saveJobs().catch(() => {});
  }

  // Both events can be what wakes the worker, before the saved jobs are read.
  relayApi.tabs.onRemoved.addListener(async tabId => {
    await ready;
    invalidateBindings(tabJobs(tabId), t("relayTabClosedPaused"), true);
  });
  // A job lives as long as the document that sends it: pushState, hash links and the navigation of
  // another frame leave it alone.
  relayApi.webNavigation?.onCommitted?.addListener(async ({ tabId }) => {
    await ready;
    for (const state of tabJobs(tabId)) if (await documentGone(state)) invalidateBindings([state], t("relayTabNavigatedPaused"));
  });

  // Trusted worker-internal surface. The discovery background runs in the same
  // service-worker global scope and is the only intended caller; content scripts
  // keep using INTERNAL_CHANNEL and cannot reach an arbitrary job command here.
  // Requests still pass `uiControl`'s extension-UI guard so the existing checks
  // are not bypassed by a second entry point.
  const relaySender = () => ({ id: relayApi.runtime.id, url: relayApi.runtime.getURL("service-worker.js") });
  globalThis.SSDownloadRelayControl = {
    start: message => uiControl({ ...message, channel: CONTROL_CHANNEL, command: "start" }, relaySender()),
    status: jobId => uiControl({ channel: CONTROL_CHANNEL, command: "status", jobId }, relaySender()),
    pause: jobId => uiControl({ channel: CONTROL_CHANNEL, command: "pause", jobId }, relaySender()),
    cancel: jobId => uiControl({ channel: CONTROL_CHANNEL, command: "cancel", jobId }, relaySender())
  };
})();
