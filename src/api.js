// window.api shim for Tauri
// Maps the original Electron preload API to Tauri commands + HTTP fetch calls.
(function () {
  const BASE = 'http://127.0.0.1:3737';

  const T = window.__TAURI__ || {};
  const invoke = (T.core && T.core.invoke) || (() => Promise.reject(new Error('Tauri not available')));
  const tauriListen = T.event && T.event.listen;

  async function getJSON(path) {
    const r = await fetch(BASE + path);
    if (!r.ok) throw new Error('HTTP ' + r.status);
    return r.json();
  }
  async function postJSON(path, body) {
    const r = await fetch(BASE + path, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: body ? JSON.stringify(body) : '{}',
    });
    return r.json();
  }
  async function putJSON(path, body) {
    const r = await fetch(BASE + path, {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: body ? JSON.stringify(body) : '{}',
    });
    return r.json();
  }
  async function delReq(path) {
    const r = await fetch(BASE + path, { method: 'DELETE' });
    return r.json();
  }

  // ── Log polling (simulates Electron's ipcRenderer.on('log')) ─────────────
  const logListeners = new Set();
  let lastLogCount = 0;
  let logPollStarted = false;
  async function pollLogs() {
    try {
      const data = await getJSON('/diagnostics/logs');
      if (data && Array.isArray(data.logs)) {
        const newLines = data.logs.slice(lastLogCount);
        lastLogCount = data.logs.length;
        for (const line of newLines) {
          for (const cb of logListeners) {
            try { cb(line + '\n'); } catch (_) {}
          }
        }
      }
    } catch (_) { /* server not up yet */ }
  }
  function startLogPolling() {
    if (logPollStarted) return;
    logPollStarted = true;
    pollLogs();
    setInterval(pollLogs, 2000);
  }

  // ── Status ───────────────────────────────────────────────────────────────
  // "Running" = HTTP control server is reachable (RTMP server always auto-starts in Tauri).
  // "Stopped" = user explicitly stopped, or server is unreachable.
  // OBS connecting/disconnecting does NOT change this badge — it only affects buffer display.
  const statusListeners = new Set();
  let lastStatus = 'Stopped';
  let userStopped = false;

  function notifyStatus(status) {
    if (status === lastStatus) return;
    lastStatus = status;
    for (const cb of statusListeners) {
      try { cb(status); } catch (_) {}
    }
  }

  // Poll server reachability only — not OBS streaming state
  let statusPollStarted = false;
  async function pollStatus() {
    if (userStopped) {
      notifyStatus('Stopped');
      return;
    }
    try {
      await getJSON('/buffer/status');
      notifyStatus('Running');
    } catch (_) {
      notifyStatus('Stopped');
    }
  }
  function startStatusPolling() {
    if (statusPollStarted) return;
    statusPollStarted = true;
    pollStatus();
    setInterval(pollStatus, 3000);
  }

  // ── Wait for backend readiness ───────────────────────────────────────────
  // Listens for Tauri's "server-ready" event; also polls as a fallback.
  let serverReady = false;
  async function waitForServer(timeoutMs = 30000) {
    if (serverReady) return true;
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      try {
        await getJSON('/buffer/status');
        serverReady = true;
        return true;
      } catch (_) {
        await new Promise(r => setTimeout(r, 300));
      }
    }
    return false;
  }
  if (tauriListen) {
    tauriListen('server-ready', () => { serverReady = true; }).catch(() => {});
  }

  // ── Public API ───────────────────────────────────────────────────────────
  window.api = {
    // Server control (no-op in Tauri — RTMP server auto-starts)
    start: async () => {
      userStopped = false;
      const ready = await waitForServer(5000);
      await pollStatus();
      return { ok: ready };
    },
    stop: async () => {
      userStopped = true;
      await pollStatus();
      return { ok: true };
    },

    // Set buffer capacity — applies immediately if not streaming, persists to disk either way
    setBufferCapacity: (seconds) => {
      invoke('set_buffer_capacity', { seconds }).catch(() => {});
    },

    isRunning: async () => {
      try {
        const data = await getJSON('/buffer/status');
        return { running: !!(data.isReady || data.bufferedDurationMs > 0) };
      } catch {
        return { running: false };
      }
    },

    // Delay control
    setDelay: async (delayMs) => {
      const r = await postJSON('/delay', { delayMs });
      return { ok: r.ok, applied: r.applied, delayMs: r.delayMs, canApply: r.canApply };
    },
    getDelay: async () => {
      try {
        const r = await getJSON('/delay');
        return { ok: true, value: r.delayMs || 0 };
      } catch {
        return { ok: false, value: 0 };
      }
    },
    getBufferStatus: async () => {
      try {
        const r = await getJSON('/buffer/status');
        return { ok: true, value: r };
      } catch {
        return { ok: false };
      }
    },
    getServerInfo: async () => {
      try {
        const r = await getJSON('/server-info');
        return { ok: true, value: r };
      } catch {
        return { ok: false };
      }
    },
    armDelay: async (delayMs) => {
      const r = await postJSON('/delay/arm', { delayMs });
      return { ok: r.ok, canApply: r.canApply };
    },
    applyDelay: async () => {
      const r = await postJSON('/delay/apply');
      return { ok: r.ok, delayMs: r.delayMs };
    },
    skipToLive: async () => {
      const r = await postJSON('/delay/skip');
      return { ok: r.ok };
    },

    setOutputDestination: async () => ({ ok: true }),

    // Destinations (inline modal)
    openDestinations: () => {
      const modal = document.getElementById('destinationsModal');
      if (modal) {
        modal.style.display = 'flex';
        if (typeof window.loadDestinationsUi === 'function') {
          window.loadDestinationsUi();
        }
      }
      return Promise.resolve();
    },
    getDestinations: async () => {
      try {
        const r = await getJSON('/destinations');
        return Array.isArray(r) ? r : [];
      } catch {
        return [];
      }
    },
    addDestination: async (dest) => {
      // Rust expects: platform, name, rtmpServer, streamKey, enabled
      const r = await postJSON('/destinations', {
        platform:   dest.platform,
        name:       dest.name,
        rtmpServer: dest.rtmpServer,
        streamKey:  dest.streamKey,
        enabled:    dest.enabled !== false,
        audioMode:  dest.audioMode,
      });
      return { ok: r.ok, id: r.id };
    },
    updateDestination: async (id, updates) => {
      const body = {};
      if (updates.platform   !== undefined) body.platform   = updates.platform;
      if (updates.name       !== undefined) body.name       = updates.name;
      if (updates.rtmpServer !== undefined) body.rtmpServer = updates.rtmpServer;
      if (updates.streamKey  !== undefined) body.streamKey  = updates.streamKey;
      if (updates.enabled    !== undefined) body.enabled    = updates.enabled;
      if (updates.audioMode  !== undefined) body.audioMode  = updates.audioMode;
      const r = await putJSON('/destinations/' + encodeURIComponent(id), body);
      return { ok: r.ok };
    },
    removeDestination: async (id) => {
      const r = await delReq('/destinations/' + encodeURIComponent(id));
      return { ok: r.ok };
    },

    // Per-forwarder health — { streamingActive, forwarders: [{ destinationId,
    // name, state, restarts, bytesSent, connectedAtMs, lastError }] }.
    // Empty forwarders list whenever OBS is not publishing.
    getForwarderHealth: async () => {
      try {
        return await getJSON('/forwarders/status');
      } catch {
        return null;
      }
    },

    // Events
    onLog: (cb) => { logListeners.add(cb); startLogPolling(); },
    onStatus: (cb) => { statusListeners.add(cb); startStatusPolling(); },

    // Window controls
    minimize: () => invoke('minimize_window').catch(() => {}),
    close:    () => invoke('hide_window').catch(() => {}),
    setAutostart: () => { /* handled in renderer via localStorage */ },

    getAppVersion:   () => invoke('get_app_version').catch(() => '1.0.0'),

    updateThemeCache: () => { /* no-op — theme stays in localStorage */ },
    getTheme: () => Promise.resolve(localStorage.getItem('obsDelay:theme')),

    openLogFile: () => invoke('open_log_file').catch(() => {}),
    pickAndSetCustomIcon: () => invoke('pick_and_set_custom_icon'),

    // Reads system clipboard via Rust. Avoids the WebView's clipboard permission
    // dialog and works whether the user copied from a browser or another app.
    readClipboardText: () => invoke('read_clipboard_text'),
    clearCustomIcon: () => invoke('clear_custom_icon'),
  };

  // ── Migration event ──────────────────────────────────────────────────────
  // Fired once on first launch when data was copied from the old Electron app.
  if (tauriListen) {
    tauriListen('migration-complete', (event) => {
      const { destinationsCount } = event.payload || {};

      // Mark setup guide as done — migrated users already know the product.
      localStorage.setItem('antiSnipe:setupComplete', 'true');

      // Notify the renderer so it can show a toast.
      if (typeof window.onMigrationComplete === 'function') {
        window.onMigrationComplete({ destinationsCount });
      }
    }).catch(() => {});
  }

  // Kick off the status + log pollers as soon as the page loads
  // (renderers subscribe later, but we still want to track lastStatus)
  window.addEventListener('DOMContentLoaded', () => {
    startStatusPolling();
    startLogPolling();
  });
})();
