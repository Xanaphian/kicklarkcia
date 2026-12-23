async function requestJson(url, options = {}) {
  const headers = new Headers(options.headers || {});
  if (options.body !== undefined) {
    headers.set("Content-Type", "application/json");
  }
  const resp = await fetch(url, {
    ...options,
    headers,
    credentials: "same-origin",
  });
  let data = null;
  const text = await resp.text();
  if (text) {
    try {
      data = JSON.parse(text);
    } catch {
      data = null;
    }
  }
  if (resp.status === 401) {
    // Only the public address asks for a login.
    window.location.replace("giris");
  }
  if (!resp.ok) {
    const message =
      (data && typeof data.error === "string" && data.error) ||
      `İstek başarısız oldu (${resp.status}).`;
    const err = new Error(message);
    err.status = resp.status;
    throw err;
  }
  return data;
}

export function getStatus() {
  return requestJson("api/status");
}

export function getRecordings() {
  return requestJson("api/recordings");
}

export function scanRecordings() {
  return requestJson("api/recordings/scan", { method: "POST" });
}

export function enqueueRecording(id) {
  return requestJson(`api/recordings/${id}/enqueue`, { method: "POST" });
}

export function retryRecording(id) {
  return requestJson(`api/recordings/${id}/retry`, { method: "POST" });
}

export function getClips(recordingId = null) {
  const qs = recordingId ? `?recording_id=${encodeURIComponent(recordingId)}` : "";
  return requestJson(`api/clips${qs}`);
}

export function getClip(id) {
  return requestJson(`api/clips/${id}`);
}

export function recutClip(id, payload) {
  return requestJson(`api/clips/${id}/recut`, {
    method: "POST",
    body: JSON.stringify(payload),
  });
}

export function deleteClip(id) {
  return requestJson(`api/clips/${id}`, { method: "DELETE" });
}

export function prepareClipSource(id, range = null) {
  const opts = { method: "POST" };
  if (range) {
    opts.body = JSON.stringify(range);
  }
  return requestJson(`api/clips/${id}/source/prepare`, opts);
}

export function getSettings() {
  return requestJson("api/settings");
}

export function updateSettings(settings) {
  return requestJson("api/settings", {
    method: "PUT",
    body: JSON.stringify(settings),
  });
}

export function clipThumbUrl(clip) {
  const v = encodeURIComponent(clip.updated_at || 0);
  return `api/clips/${clip.id}/thumb?v=${v}`;
}

export function clipStripUrl(clip) {
  const v = encodeURIComponent(clip.updated_at || 0);
  return `api/clips/${clip.id}/strip?v=${v}`;
}

export function clipSourceUrl(clip) {
  const v = encodeURIComponent(clip.updated_at || 0);
  return `api/clips/${clip.id}/source?v=${v}`;
}

export function clipVideoUrl(clip) {
  const v = encodeURIComponent(clip.updated_at || 0);
  return `api/clips/${clip.id}/video?v=${v}`;
}

export function clipDownloadUrl(clip) {
  return `api/clips/${clip.id}/download`;
}

export function clipSourceDownloadUrl(clip) {
  return `api/clips/${clip.id}/source/download`;
}

/** In low-disk mode the file is made first, so waiting and errors show on the page. */
export function prepareClipFile(id) {
  return requestJson(`api/clips/${id}/prepare`, { method: "POST" });
}

export function getReceiver() {
  return requestJson("api/receiver");
}

export function createReceiverToken() {
  return requestJson("api/receiver/token", { method: "POST" });
}

export function deleteReceiverToken() {
  return requestJson("api/receiver/token", { method: "DELETE" });
}

export function getRemote() {
  return requestJson("api/remote");
}

export function setRemotePassword(password) {
  return requestJson("api/remote/password", {
    method: "PUT",
    body: JSON.stringify({ password }),
  });
}

export function signOut() {
  return requestJson("api/logout", { method: "POST" });
}
