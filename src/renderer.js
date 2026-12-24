// Renderer glue for the UI. Uses `window.api` exposed by api.js.
const $ = (id) => document.getElementById(id);

// ── Secret debug hotkey: Ctrl+Shift+D dumps HTML + computed styles ─────────
// Saves to %APPDATA%\com.antisnipe.app\debug_dump_{ts}.txt and opens Explorer.
// Meant for diagnosing CSS / CSP issues in production where DevTools is off.
document.addEventListener('keydown', async (e) => {
    if (!(e.ctrlKey && e.shiftKey && (e.key === 'D' || e.key === 'd'))) return;
    e.preventDefault();

    const lines = [];
    lines.push('=== AntiSnipe UI Debug Dump ===');
    lines.push('Timestamp: ' + new Date().toISOString());
    lines.push('UserAgent: ' + navigator.userAgent);
    lines.push('Viewport:  ' + window.innerWidth + 'x' + window.innerHeight);
    lines.push('');

    // CSP as seen by the renderer
    const cspMeta = document.querySelector('meta[http-equiv="Content-Security-Policy"]');
    lines.push('CSP meta: ' + (cspMeta ? cspMeta.content : '(none — using HTTP header)'));
    lines.push('');

    // Critical elements: existence + computed display/visibility/position
    lines.push('=== Computed styles (critical elements) ===');
    const ids = [
        'appContent', 'setupModal', 'themeModal',
        'destinationsModal', 'migrationToast', 'loadingOverlay',
        'bufferStatus', 'armedDelaySection', 'skipToLive',
        'settingsPanel',
        'start', 'stop', 'statusBadge', 'presetsContainer',
    ];
    for (const id of ids) {
        const el = document.getElementById(id);
        if (!el) { lines.push(`#${id}: NOT FOUND`); continue; }
        const cs = getComputedStyle(el);
        lines.push(`#${id}: display=${cs.display} visibility=${cs.visibility} opacity=${cs.opacity} pos=${cs.position} z=${cs.zIndex} inline-style="${el.getAttribute('style') || ''}"`);
    }
    lines.push('');

    // All stylesheets
    lines.push('=== Loaded stylesheets ===');
    for (const ss of document.styleSheets) {
        try {
            const rules = Array.from(ss.cssRules || []);
            lines.push(`  ${ss.href || '(inline)'} — ${rules.length} rules`);
        } catch (err) {
            lines.push(`  ${ss.href || '(inline)'} — INACCESSIBLE (${err.message})`);
        }
    }
    lines.push('');

    // localStorage contents (for setup/theme/preset state)
    lines.push('=== localStorage ===');
    try {
        for (let i = 0; i < localStorage.length; i++) {
            const k = localStorage.key(i);
            const v = localStorage.getItem(k);
            lines.push(`  ${k} = ${v && v.length > 200 ? v.slice(0, 200) + '…' : v}`);
        }
    } catch (err) { lines.push('  (unavailable: ' + err.message + ')'); }
    lines.push('');

    lines.push('=== Full document HTML ===');
    lines.push(document.documentElement.outerHTML);

    const content = lines.join('\n');
    try {
        const path = await window.__TAURI__.core.invoke('save_debug_dump', { content });
        alert('Debug dump saved:\n' + path + '\n\nExplorer opens to the file — send it for analysis.');
    } catch (err) {
        // Fall back to clipboard if the Tauri command fails
        try {
            await navigator.clipboard.writeText(content);
            alert('Tauri save failed (' + err + '). Dump copied to clipboard instead.');
        } catch (_) {
            alert('Dump failed: ' + err);
        }
    }
});

// ─── Element shortcuts ──────────────────────────────────────────────────────
const minBtn = $('minBtn');
const closeBtn = $('closeBtn');
const startBtn = $('start');
const stopBtn = $('stop');
const statusBadge = $('statusBadge');
const logEl = $('log');
const autostart = $('autostart');
const toggleLogBtn = $('toggleLog');
const skipToLiveBtn = $('skipToLive');
const toggleLogCollapse = $('toggleLogCollapse');
const logContainer = $('logContainer');
const logIcon = $('logIcon');

const DEFAULT_PORT = 1936;

// ─── Theme Engine ──────────────────────────────────────────────────────────
const DEFAULT_THEME = {
    v: 1,
    colors: {
        bg: '#F3F3F1', surface: '#FFFFFF', surfaceDeep: '#E8E8E5',
        brown: '#171817', brownMid: '#3F4240', brownLight: '#747875',
        tan: '#747875', cream: '#FFFFFF',
        accent: '#202220', accentDark: '#090A09',
        success: '#4E6655', warning: '#8B6A39', danger: '#9B4D49'
    },
    font: 'Inter',
    radius: 10
};

// ─── Theme System v2 ──────────────────────────────────────────────────────
// Schema, presets, validator all live in theme-schema/. This module only
// handles application:
// reading from localStorage, applying to DOM, migration, recovery.

const THEME_SCHEMA = window.AntiSnipeThemeSchema;
if (!THEME_SCHEMA) {
    console.error('[theme] AntiSnipeThemeSchema global missing — theme files not loaded');
}

const FONT_STACKS = {
    'Roboto Slab':   '"Roboto Slab", Rockwell, Georgia, serif',
    'Inter':         '"Inter", -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif',
    'Georgia':       'Georgia, "Times New Roman", serif',
    'Space Mono':    '"Space Mono", "Courier New", Courier, monospace',
    'JetBrains Mono':'"JetBrains Mono", "SF Mono", Menlo, Consolas, monospace',
};

const COLOR_VAR_MAP_V2 = {
    bg: '--bg',
    surface: '--surface',
    surfaceDeep: '--surface-deep',
    text: '--text',
    textMid: '--text-mid',
    textMuted: '--text-muted',
    accent: '--accent',
    accentDark: '--accent-dark',
    success: '--success',
    warning: '--warning',
    danger: '--danger',
};

// Legacy aliases — ensure existing CSS rules that reference --brown, --tan,
// --cream keep working under any theme. These are derived from semantic vars.
function applyLegacyAliases(root, colors) {
    root.style.setProperty('--brown', colors.text);
    root.style.setProperty('--brown-mid', colors.textMid);
    root.style.setProperty('--brown-light', colors.textMuted);
    root.style.setProperty('--tan', colors.textMuted);
    // --cream is conceptually "high-contrast text for dark/colored surfaces"
    // (used on title bar, primary button, success/danger fills). Derive from
    // --text's luminance so it's always readable regardless of palette:
    //   light --text (dark mode)  -> cream is dark
    //   dark --text  (light mode) -> cream is white
    // Previously this was tied to bg, which broke for light palettes whose
    // bg ≈ surface — primary-button text became invisible.
    root.style.setProperty('--cream', isLight(colors.text) ? '#0F0F12' : '#FFFFFF');
    root.style.setProperty('--card-bg', colors.surface);
    root.style.setProperty('--muted', colors.textMuted);
}

function isLight(hex) {
    const r = parseInt(hex.slice(1, 3), 16);
    const g = parseInt(hex.slice(3, 5), 16);
    const b = parseInt(hex.slice(5, 7), 16);
    return (r * 299 + g * 587 + b * 114) / 1000 > 140;
}

/**
 * Apply a v2 theme to the DOM. Pure side-effect — no persistence.
 * Throws if `theme` is not a valid v2 theme; caller should catch.
 */
function applyThemeToDOM(theme) {
    if (!theme || theme.v !== 2 || !theme.colors || !theme.mode) {
        throw new Error('Theme must be v2 with mode + colors');
    }
    const root = document.documentElement;
    // Mode first — triggers the body[data-mode] CSS rules.
    document.body.dataset.mode = theme.mode;
    // Then semantic colors.
    for (const [key, varName] of Object.entries(COLOR_VAR_MAP_V2)) {
        if (theme.colors[key]) root.style.setProperty(varName, theme.colors[key]);
    }
    // Legacy aliases for the CSS rules that still reference v1 var names.
    applyLegacyAliases(root, theme.colors);
    // Font + radius.
    const fontStack = FONT_STACKS[theme.font] || FONT_STACKS['Roboto Slab'];
    root.style.setProperty('--font', fontStack);
    root.style.setProperty('--font-display', fontStack);
    root.style.setProperty('--radius', `${theme.radius}px`);
}

function loadStoredTheme() {
    try {
        const raw = localStorage.getItem('obsDelay:theme');
        if (!raw) return null;
        const parsed = JSON.parse(raw);
        if (!parsed) return null;
        // v1 → v2 migration (silent, persistent).
        if (parsed.v === 1) {
            const oldId = localStorage.getItem('antiSnipe:activePresetId');
            const newId = THEME_SCHEMA.mapV1PresetId(oldId) || 'studio-light';
            const canonical = THEME_SCHEMA.getPreset(newId) || THEME_SCHEMA.getDefaultPreset();
            localStorage.setItem('antiSnipe:activePresetId', canonical.id);
            localStorage.setItem('obsDelay:theme', JSON.stringify(THEME_SCHEMA.presetToTheme(canonical)));
            return THEME_SCHEMA.presetToTheme(canonical);
        }
        if (parsed.v === 2) {
            // Built-in novelty palettes were removed, but website-created
            // custom themes remain a supported, persistent power-user path.
            const activeId = localStorage.getItem('antiSnipe:activePresetId');
            if (activeId === 'custom') {
                const result = THEME_SCHEMA.validate(parsed);
                if (result.ok) return result.theme;
            }
            const canonical = activeId ? THEME_SCHEMA.getPreset(activeId) : null;
            if (canonical) return THEME_SCHEMA.presetToTheme(canonical);
            localStorage.removeItem('obsDelay:theme');
            localStorage.removeItem('antiSnipe:activePresetId');
            return null;
        }
        return null;
    } catch (e) {
        console.warn('[theme] failed to load stored theme', e);
        return null;
    }
}

function loadTheme() {
    let theme = loadStoredTheme();
    if (!theme) {
        // No stored theme (or unreadable) — use default preset.
        const def = THEME_SCHEMA.getDefaultPreset();
        theme = THEME_SCHEMA.presetToTheme(def);
        if (!localStorage.getItem('antiSnipe:activePresetId')) {
            localStorage.setItem('antiSnipe:activePresetId', def.id);
        }
    }
    try {
        applyThemeToDOM(theme);
        document.body.classList.remove('theme-broken');
    } catch (e) {
        // Last-resort fallback: apply default + raise the broken flag so
        // safety.css surfaces the recovery UI.
        console.error('[theme] applyThemeToDOM threw — entering recovery mode', e);
        document.body.classList.add('theme-broken');
        try {
            applyThemeToDOM(THEME_SCHEMA.presetToTheme(THEME_SCHEMA.getDefaultPreset()));
            document.body.classList.remove('theme-broken');
        } catch (_) {
            // Truly broken — leave the flag set so the user sees recovery UI.
        }
    }
}

function handleApplyTheme() {
    const textarea = $('themeCodeInput');
    const errorEl = $('themeError');
    if (!textarea) return;
    const configStr = textarea.value.trim();
    if (!configStr) {
        if (errorEl) { errorEl.textContent = 'Paste a theme code first.'; errorEl.style.display = 'block'; }
        return;
    }
    const decoded = THEME_SCHEMA.decode(configStr);
    if (!decoded) {
        if (errorEl) {
            errorEl.textContent = 'Could not decode theme code. Check that you copied all of it.';
            errorEl.style.display = 'block';
        }
        return;
    }
    // Try v1 first (auto-upgrade on paste so older shared codes still work).
    const theme = decoded.v === 1 ? THEME_SCHEMA.migrateV1(decoded) : decoded;
    const result = THEME_SCHEMA.validate(theme);
    if (!result.ok) {
        if (errorEl) {
            errorEl.textContent = result.errors[0];
            errorEl.style.display = 'block';
        }
        return;
    }
    try {
        applyThemeToDOM(result.theme);
    } catch (e) {
        if (errorEl) {
            errorEl.textContent = 'Theme could not be applied: ' + e.message;
            errorEl.style.display = 'block';
        }
        return;
    }
    localStorage.setItem('obsDelay:theme', JSON.stringify(result.theme));
    localStorage.setItem('antiSnipe:activePresetId', 'custom');
    document.body.classList.remove('theme-broken');
    if (errorEl) errorEl.style.display = 'none';
    textarea.value = '';
    updatePastePreview('');
    renderThemeCards();
    const modal = $('themeModal');
    if (modal) modal.style.display = 'none';
}
window.handleApplyTheme = handleApplyTheme;

function handleResetTheme() {
    handleSelectPreset('studio-light');
    const modal = $('themeModal');
    if (modal) modal.style.display = 'none';
}
window.handleResetTheme = handleResetTheme;

function handleSelectPreset(id) {
    const preset = THEME_SCHEMA.getPreset(id);
    if (!preset) return;
    const theme = THEME_SCHEMA.presetToTheme(preset);
    try {
        applyThemeToDOM(theme);
        document.body.classList.remove('theme-broken');
    } catch (e) {
        console.error('[theme] preset apply failed', e);
        return;
    }
    localStorage.setItem('obsDelay:theme', JSON.stringify(theme));
    localStorage.setItem('antiSnipe:activePresetId', id);
    renderThemeCards();
}

function renderThemeCards() {
    const grid = $('themePresetGrid');
    if (!grid) return;
    const activeId = localStorage.getItem('antiSnipe:activePresetId') || 'studio-light';
    const SWATCH_KEYS = ['bg', 'surface', 'surfaceDeep', 'text'];
    const presets = THEME_SCHEMA.presets;
    grid.innerHTML = presets.map((t) => `
        <div class="theme-card${t.id === activeId ? ' active' : ''}" data-preset-id="${t.id}" data-mode="${t.mode}">
            <div class="theme-card-name">${t.name}</div>
            <div class="theme-card-desc">${t.description}</div>
            <div class="theme-swatches">
                ${SWATCH_KEYS.map((k) => `<span class="theme-swatch" style="background:${t.colors[k]};"></span>`).join('')}
            </div>
        </div>
    `).join('');
    grid.querySelectorAll('.theme-card').forEach((card) => {
        card.addEventListener('click', () => handleSelectPreset(card.dataset.presetId));
    });
}

// Live mini-preview for the paste-zone. Updates whenever the textarea changes.
function updatePastePreview(b64) {
    const preview = $('themePastePreview');
    if (!preview) return;
    if (!b64 || !b64.trim()) {
        preview.style.display = 'none';
        preview.removeAttribute('data-mode');
        return;
    }
    const decoded = THEME_SCHEMA.decode(b64.trim());
    const theme = decoded && decoded.v === 1 ? THEME_SCHEMA.migrateV1(decoded) : decoded;
    if (!theme || !theme.colors || !theme.mode) {
        preview.style.display = 'block';
        preview.setAttribute('data-mode', 'invalid');
        preview.innerHTML = `<span style="color:var(--danger); font-size:9px; letter-spacing:0.1em;">⚠ INVALID CODE</span>`;
        return;
    }
    const c = theme.colors;
    preview.style.display = 'block';
    preview.setAttribute('data-mode', theme.mode);
    preview.style.background = c.bg;
    preview.style.color = c.text;
    preview.innerHTML = `
      <div style="background:${c.surface}; border:2px solid ${c.text}; border-radius:${theme.radius}px; padding:10px; font-family:'${theme.font}',serif;">
        <div style="font-size:10px; font-weight:900; letter-spacing:0.1em; text-transform:uppercase;">PREVIEW · ${theme.mode}</div>
        <div style="font-size:9px; color:${c.textMuted}; margin-top:3px;">Sample body text</div>
        <div style="margin-top:7px; display:flex; gap:5px; align-items:center;">
          <span style="background:${c.accent}; color:${c.bg}; padding:3px 8px; font-size:8px; font-weight:900; letter-spacing:0.1em; border-radius:${Math.max(0, theme.radius - 1)}px;">BUTTON</span>
          <span style="background:${c.success}; width:6px; height:6px; border-radius:50%;"></span>
          <span style="font-size:8px; color:${c.success}; letter-spacing:0.08em;">RUNNING</span>
        </div>
      </div>`;
}
window.updatePastePreview = updatePastePreview;

// Always-on Ctrl+Shift+R recovery handler. Attached to document so it works
// even if the body is invisible. Resets to default preset and clears the
// theme-broken flag.
document.addEventListener('keydown', (e) => {
    if ((e.ctrlKey || e.metaKey) && e.shiftKey && (e.key === 'R' || e.key === 'r')) {
        e.preventDefault();
        e.stopPropagation();
        try {
            const def = THEME_SCHEMA.getDefaultPreset();
            const theme = THEME_SCHEMA.presetToTheme(def);
            applyThemeToDOM(theme);
            localStorage.setItem('obsDelay:theme', JSON.stringify(theme));
            localStorage.setItem('antiSnipe:activePresetId', def.id);
            document.body.classList.remove('theme-broken');
            renderThemeCards();
        } catch (err) {
            console.error('[theme] recovery failed', err);
        }
    }
});

// Visible recovery button (rendered by safety.css when body.theme-broken).
document.addEventListener('DOMContentLoaded', () => {
    const btn = document.getElementById('themeRecoveryBtn');
    if (btn) {
        btn.addEventListener('click', () => {
            const def = THEME_SCHEMA.getDefaultPreset();
            const theme = THEME_SCHEMA.presetToTheme(def);
            try { applyThemeToDOM(theme); } catch (_) {}
            localStorage.setItem('obsDelay:theme', JSON.stringify(theme));
            localStorage.setItem('antiSnipe:activePresetId', def.id);
            document.body.classList.remove('theme-broken');
            renderThemeCards();
        });
    }
});

// ─── Custom Icon ───────────────────────────────────────────────────────────

function loadCustomIcon() {
    const dataUrl = localStorage.getItem('antiSnipe:customIconDataUrl');
    const svgEl   = $('titleBarIconSvg');
    const imgEl   = $('titleBarIconCustom');
    const preview = $('iconPreview');
    const resetBtn = $('resetIconBtn');
    if (dataUrl) {
        if (svgEl) svgEl.style.display = 'none';
        if (imgEl) { imgEl.src = dataUrl; imgEl.style.display = 'inline-block'; }
        if (preview) { preview.src = dataUrl; preview.classList.add('visible'); }
        if (resetBtn) resetBtn.style.display = '';
    } else {
        if (svgEl) svgEl.style.display = '';
        if (imgEl) { imgEl.src = ''; imgEl.style.display = 'none'; }
        if (preview) { preview.src = ''; preview.classList.remove('visible'); }
        if (resetBtn) resetBtn.style.display = 'none';
    }
}

async function handleChangeIcon() {
    const btn = $('changeIconBtn');
    if (btn) { btn.disabled = true; btn.textContent = 'Picking...'; }
    try {
        const dataUrl = await window.api.pickAndSetCustomIcon();
        localStorage.setItem('antiSnipe:customIconDataUrl', dataUrl);
        loadCustomIcon();
    } catch (err) {
        if (err !== 'cancelled' && !String(err).includes('cancelled')) {
            appendLog(`[Icon] Failed to set custom icon: ${err}\n`);
        }
    } finally {
        if (btn) { btn.disabled = false; btn.textContent = 'Change Icon'; }
    }
}

async function handleResetIcon() {
    try {
        await window.api.clearCustomIcon();
    } catch (_) {}
    localStorage.removeItem('antiSnipe:customIconDataUrl');
    loadCustomIcon();
}

// ─── Armed delay elements ──────────────────────────────────────────────────
const armedDelaySection = $('armedDelaySection');
const armedDelayValue = $('armedDelayValue');
const applyArmedDelayBtn = $('applyArmedDelay');
const cancelArmedDelayBtn = $('cancelArmedDelay');

let currentArmedDelayMs = 0;
let armedPresetIndex = -1;

if (minBtn)   minBtn.onclick   = () => window.api.minimize();
if (closeBtn) closeBtn.onclick = () => window.api.close();

// ─── Preset management ─────────────────────────────────────────────────────
const presetsContainer = $('presetsContainer');
const newPresetName = $('newPresetName');
const newPresetDelay = $('newPresetDelay');
const addPresetBtn = $('addPreset');
const addPresetRow = $('addPresetRow');
const toggleAddPresetBtn = $('toggleAddPreset');

if (toggleAddPresetBtn && addPresetRow) {
    toggleAddPresetBtn.onclick = () => {
        const isHidden = addPresetRow.style.display === 'none';
        addPresetRow.style.display = isHidden ? 'flex' : 'none';
        toggleAddPresetBtn.textContent = isHidden ? '−' : '+';
        toggleAddPresetBtn.style.opacity = isHidden ? '1' : '0.5';
    };
}

let presets = [
    { name: '5s',  delay: 5000  },
    { name: '15s', delay: 15000 },
    { name: '30s', delay: 30000 },
];

// ─── Log handling ──────────────────────────────────────────────────────────
const MAX_LOG_LINES = 50;
const MAX_BATCH_SIZE = 20;
let pendingLogs = [];
let logFlushTimeout = null;
let isFlushScheduled = false;

function shouldFilterLog(line) {
    return [
        /\[BUFFER\] State:/,
        /\[API\] GET \/delay/,
        /\[API\] GET \/buffer/,
        /frame=.*fps=.*time=/,
        /\[ENCODER\].*frame=/,
    ].some((f) => f.test(line));
}

function flushLogs() {
    if (pendingLogs.length === 0 || !logEl) { isFlushScheduled = false; return; }
    const batchSize = Math.min(pendingLogs.length, MAX_BATCH_SIZE);
    logEl.value += pendingLogs.splice(0, batchSize).join('');
    const lineCount = logEl.value.split('\n').length;
    if (lineCount > MAX_LOG_LINES + 10) {
        const lines = logEl.value.split('\n');
        logEl.value = lines.slice(lines.length - MAX_LOG_LINES).join('\n');
    }
    logEl.scrollTop = logEl.scrollHeight;
    if (pendingLogs.length > 0) requestAnimationFrame(flushLogs);
    else { isFlushScheduled = false; logFlushTimeout = null; }
}

function appendLog(line) {
    if (shouldFilterLog(line)) return;
    if (/failed|error|unable|disconnect/i.test(line)) {
        document.body.classList.add('has-diagnostic-alert');
        const trigger = $('toggleLogCollapse');
        if (trigger) trigger.firstChild.textContent = 'Troubleshooting needed ';
    }
    pendingLogs.push(line);
    if (!isFlushScheduled) {
        isFlushScheduled = true;
        if (logFlushTimeout) clearTimeout(logFlushTimeout);
        logFlushTimeout = setTimeout(() => requestAnimationFrame(flushLogs), 100);
    }
}

// ─── Buffer Capacity ───────────────────────────────────────────────────────
const BUFFER_SIZE_OPTIONS = [
    { label: '60s',  seconds: 60  },
    { label: '90s',  seconds: 90  },
    { label: '2m',   seconds: 120 },
    { label: '3m',   seconds: 180 },
    { label: '5m',  seconds: 300 },
];

let bufferSizeSeconds = parseInt(localStorage.getItem('obsDelay:bufferSize') || '60', 10);

function renderBufferSizeChips(disabled = false) {
    const container = $('bufferSizeChips');
    if (!container) return;
    container.innerHTML = '';
    BUFFER_SIZE_OPTIONS.forEach(({ label, seconds }) => {
        const btn = document.createElement('button');
        btn.textContent = label;
        btn.title = disabled ? 'Stop the server to change delay storage limit' : `${seconds} second delay storage limit`;
        btn.disabled = disabled;
        btn.style.cssText = `
            font-family: var(--font); font-size: 9px; font-weight: 700;
            letter-spacing: 0.08em; text-transform: uppercase;
            padding: 3px 7px; border-radius: 2px;
            cursor: ${disabled ? 'not-allowed' : 'pointer'};
            opacity: ${disabled ? '0.4' : '1'};
            border: 1.5px solid ${seconds === bufferSizeSeconds ? 'var(--brown)' : 'rgba(44,26,14,0.2)'};
            background: ${seconds === bufferSizeSeconds ? 'var(--brown)' : 'transparent'};
            color: ${seconds === bufferSizeSeconds ? 'var(--cream)' : 'var(--brown-light)'};
            transition: all 0.1s;`;
        btn.addEventListener('click', () => {
            if (disabled) return;
            bufferSizeSeconds = seconds;
            localStorage.setItem('obsDelay:bufferSize', String(seconds));
            renderBufferSizeChips(false);
            // Apply immediately (if not streaming) + persist to disk
            if (window.api && window.api.setBufferCapacity) {
                window.api.setBufferCapacity(seconds);
            }
        });
        container.appendChild(btn);
    });
}
renderBufferSizeChips();

// ─── Server start/stop ─────────────────────────────────────────────────────
let serverTransitioning = false;

async function startServer() {
    if (startBtn.disabled || serverTransitioning) return;
    serverTransitioning = true;
    startBtn.disabled = true;
    appendLog(`Starting AntiSnipe on port ${DEFAULT_PORT}...\n`);
    setStatus('Running');
    try {
        const res = await window.api.start({ port: DEFAULT_PORT, delay: 0, bufferSize: bufferSizeSeconds });
        if (!res.ok) {
            appendLog(`Failed to start: ${res.message || 'unknown'}\n`);
            setStatus('Stopped');
        }
    } finally {
        serverTransitioning = false;
        startBtn.disabled = serverTransitioning;
    }
}

async function stopServer() {
    if (stopBtn.disabled || serverTransitioning) return;
    serverTransitioning = true;
    startBtn.disabled = true;
    appendLog('Stopping server...\n');
    try {
        await window.api.stop();
        setStatus('Stopped');
    } finally {
        serverTransitioning = false;
        startBtn.disabled = serverTransitioning;
    }
}

function setStatus(s) {
    statusBadge.textContent = s;
    const connectionDot = $('connectionDot');
    const connectionState = $('connectionState');
    const connectionDetail = $('connectionDetail');
    const toggleLabel = $('broadcastToggleLabel');
    const toggleHint = $('broadcastToggleHint');
    const serverCheck = $('setupServerCheck');
    if (s === 'Running') {
        statusBadge.className = 'status-badge running';
        startBtn.disabled = false;
        startBtn.classList.add('is-running');
        if (toggleLabel) toggleLabel.textContent = 'Stop console';
        if (toggleHint) toggleHint.textContent = 'End local stream routing';
        stopBtn.disabled = false;
        if (connectionDot) connectionDot.className = 'is-running';
        if (connectionState) connectionState.textContent = 'Waiting for OBS';
        if (connectionDetail) connectionDetail.textContent = 'The console is ready for an incoming OBS stream.';
        if (serverCheck) serverCheck.classList.add('is-complete');
        renderBufferSizeChips(true);
    } else {
        statusBadge.className = 'status-badge';
        startBtn.disabled = false;
        startBtn.classList.remove('is-running');
        if (toggleLabel) toggleLabel.textContent = 'Start console';
        if (toggleHint) toggleHint.textContent = 'Listen for OBS video';
        stopBtn.disabled = true;
        if (connectionDot) connectionDot.className = '';
        if (connectionState) connectionState.textContent = 'AntiSnipe is stopped';
        if (connectionDetail) connectionDetail.textContent = 'Start the console, then go live in OBS.';
        if (serverCheck) serverCheck.classList.remove('is-complete');
        const obsCheck = $('setupObsCheck'); if (obsCheck) obsCheck.classList.remove('is-complete');
        const bufCard = $('bufferStatus');
        if (bufCard) bufCard.style.display = 'none';
        const bf = $('bufferFill');       if (bf) bf.style.width = '0%';
        const bd = $('bufferDuration');   if (bd) bd.textContent = '0.0s buffered';
        const adv = $('activeDelayValue'); if (adv) adv.textContent = '0s';
        const bs = $('bufferState');      if (bs) { bs.textContent = 'LIVE'; bs.className = 'buffer-state live'; }
        const bt = $('bufferTarget');     if (bt) bt.textContent = 'Ready for instant delay';
        if (skipToLiveBtn) skipToLiveBtn.style.display = 'none';
        if (armedDelaySection) armedDelaySection.style.display = 'none';
        armedPresetIndex = -1;
        renderPresets();
        renderBufferSizeChips(false);
        clearArmedDelay();
    }
}

if (startBtn) startBtn.addEventListener('click', () => {
    if (statusBadge.classList.contains('running')) stopServer();
    else startServer();
});
if (stopBtn)  stopBtn.addEventListener('click', stopServer);

function renderPresets() {
    if (!presetsContainer) return;
    presetsContainer.innerHTML = '';
    presets.forEach((p, index) => {
        const chip = document.createElement('div');
        chip.className = 'preset-chip';
        chip.dataset.index = index;
        if (armedPresetIndex === index) chip.classList.add('armed');

        const title = document.createElement('span');
        title.textContent = p.name;
        chip.appendChild(title);

        const del = document.createElement('span');
        del.className = 'preset-del';
        del.textContent = '×';
        del.onclick = (e) => {
            e.stopPropagation();
            presets.splice(index, 1);
            if (armedPresetIndex === index) clearArmedDelay();
            else if (armedPresetIndex > index) armedPresetIndex--;
            savePresets();
            renderPresets();
        };
        chip.appendChild(del);

        chip.onclick = async () => {
            const delayS = p.delay / 1000;
            appendLog(`Arming preset ${p.name}: ${delayS}s...\n`);
            const res = await window.api.armDelay(p.delay);
            if (res && res.ok) {
                currentArmedDelayMs = p.delay;
                armedPresetIndex = index;
                showArmedDelayUI(p.delay, res.canApply);
                renderPresets();
                appendLog(`${delayS}s delay loading — click Apply once the buffer fills.\n`);
            } else {
                appendLog(`Failed to arm delay: ${res && res.error ? res.error : JSON.stringify(res)}\n`);
            }
        };

        presetsContainer.appendChild(chip);
    });
}

function showArmedDelayUI(delayMs, canApply) {
    if (!armedDelaySection) return;
    armedDelaySection.style.display = 'block';
    armedDelayValue.textContent = `${delayMs / 1000}s`;
    updateApplyButtonState(canApply, 0);
}

/**
 * Update the apply-delay button's visible state.
 * - When the buffer has filled enough: ready to apply (sentence-case label).
 * - While loading: show the progress so users know what's happening AND
 *   roughly how long until they can hit go.
 *
 * `bufferedMs` (optional, falsy → unknown) drives the progress percentage.
 * When unknown we fall back to a simple "Buffering…" label.
 */
function updateApplyButtonState(canApply, bufferedMs) {
    if (!applyArmedDelayBtn) return;
    const seconds = currentArmedDelayMs / 1000;
    if (canApply) {
        applyArmedDelayBtn.disabled = false;
        applyArmedDelayBtn.textContent = `Apply ${seconds}s Delay`;
        applyArmedDelayBtn.classList.add('ready');
    } else {
        applyArmedDelayBtn.disabled = true;
        applyArmedDelayBtn.classList.remove('ready');
        if (typeof bufferedMs === 'number' && currentArmedDelayMs > 0) {
            const pct = Math.min(99, Math.floor((bufferedMs / currentArmedDelayMs) * 100));
            applyArmedDelayBtn.textContent = `Loading ${seconds}s delay · ${pct}%`;
        } else {
            applyArmedDelayBtn.textContent = 'Buffering…';
        }
    }
}

function clearArmedDelay() {
    currentArmedDelayMs = 0;
    armedPresetIndex = -1;
    if (armedDelaySection) armedDelaySection.style.display = 'none';
    renderPresets();
}

if (applyArmedDelayBtn) {
    applyArmedDelayBtn.onclick = async () => {
        if (currentArmedDelayMs === 0) return;
        appendLog(`Applying ${currentArmedDelayMs / 1000}s delay NOW (instant time-jump)...\n`);
        const appliedSec = currentArmedDelayMs / 1000;
        const res = await window.api.applyDelay();
        if (res && res.ok) {
            appendLog(`SUCCESS! Stream jumped back ${appliedSec}s. Now delayed.\n`);
            clearArmedDelay();
        } else {
            appendLog(`Failed to apply delay: ${res && res.error ? res.error : JSON.stringify(res)}\n`);
        }
    };
}
if (cancelArmedDelayBtn) {
    cancelArmedDelayBtn.onclick = async () => {
        appendLog('Armed delay cancelled.\n');
        await window.api.armDelay(0);
        clearArmedDelay();
    };
}

function savePresets() { localStorage.setItem('obsDelay:presets', JSON.stringify(presets)); }
function loadPresets() {
    try { const raw = localStorage.getItem('obsDelay:presets'); if (raw) presets = JSON.parse(raw); }
    catch (e) { console.error('Failed to load presets', e); }
    renderPresets();
}

if (addPresetBtn) {
    addPresetBtn.addEventListener('click', () => {
        const name = newPresetName.value.trim();
        const delayS = Number(newPresetDelay.value);
        if (!name || isNaN(delayS)) return;
        presets.push({ name, delay: delayS * 1000 });
        savePresets();
        renderPresets();
        newPresetName.value = '';
        newPresetDelay.value = '';
        if (addPresetRow) {
            addPresetRow.style.display = 'none';
            if (toggleAddPresetBtn) { toggleAddPresetBtn.textContent = '+'; toggleAddPresetBtn.style.opacity = '0.5'; }
        }
    });
}

const copyOverlayBtn = $('copyOverlayUrl');
if (copyOverlayBtn) {
    copyOverlayBtn.addEventListener('click', () => {
        navigator.clipboard.writeText('http://localhost:3737/overlay').then(() => {
            copyOverlayBtn.textContent = 'Copied!';
            setTimeout(() => { copyOverlayBtn.textContent = 'Copy'; }, 2000);
        }).catch(() => {});
    });
}

// ─── Event subscriptions ───────────────────────────────────────────────────
window.api.onLog((d) => appendLog(d));
window.api.onStatus((s) => setStatus(s));

if (skipToLiveBtn) {
    skipToLiveBtn.addEventListener('click', async () => {
        // Optimistic UI — hide immediately so it doesn't feel laggy
        skipToLiveBtn.style.display = 'none';
        skipToLiveBtn.disabled = true;

        appendLog('Skipping to LIVE (0 delay)...\n');
        const res = await window.api.skipToLive();

        if (!res || !res.ok) {
            // Restore button on failure
            skipToLiveBtn.disabled = false;
            skipToLiveBtn.style.display = 'block';
            appendLog(`Skip failed: ${res && res.error ? res.error : JSON.stringify(res)}\n`);
            return;
        }

        skipToLiveBtn.disabled = false;
        clearArmedDelay();
        appendLog('Now LIVE — stream jumped to real-time (0ms delay)\n');

        // Immediately reflect the live state in the buffer card
        const stateEl = $('bufferState');
        if (stateEl) { stateEl.textContent = 'LIVE'; stateEl.className = 'buffer-state live'; }
        const bt = $('bufferTarget');
        if (bt) bt.textContent = 'Ready for instant delay';
        const bf = $('bufferFill');
        if (bf) bf.style.width = '0%';
        const bd = $('bufferDuration');
        if (bd) bd.textContent = '0.0s buffered';
    });
}

// ─── Refresh loop ──────────────────────────────────────────────────────────
const refreshDelay = async () => {
    const buf = await window.api.getBufferStatus();
    if (!buf || !buf.ok || !buf.value) return;
    const data = buf.value;
    const container = $('bufferStatus');
    if (statusBadge.className !== 'status-badge running') return;
    if (container) container.style.display = 'block';

    const connectionDot = $('connectionDot');
    const connectionState = $('connectionState');
    const connectionDetail = $('connectionDetail');
    const obsCheck = $('setupObsCheck');
    if (connectionDot) connectionDot.className = 'is-receiving';
    if (obsCheck) obsCheck.classList.add('is-complete');
    if (data.state === 'DELAYED') {
        if (connectionState) connectionState.textContent = 'Receiving video · delay active';
        if (connectionDetail) connectionDetail.textContent = `${(data.targetDelayMs / 1000).toFixed(0)} seconds behind live.`;
    } else if (data.armedDelayMs > 0 && data.bufferedDurationMs >= data.armedDelayMs - 1000) {
        if (connectionState) connectionState.textContent = 'Buffer ready';
        if (connectionDetail) connectionDetail.textContent = 'Your prepared delay can be applied now.';
    } else {
        if (connectionState) connectionState.textContent = 'Receiving video';
        if (connectionDetail) connectionDetail.textContent = 'OBS is connected and the protected output is healthy.';
    }

    const fillPercent = data.maxBufferDurationMs > 0
        ? Math.min((data.bufferedDurationMs / data.maxBufferDurationMs) * 100, 100)
        : 0;
    const bf = $('bufferFill');     if (bf) bf.style.width = `${fillPercent}%`;
    const bd = $('bufferDuration'); if (bd) bd.textContent = `${(data.bufferedDurationMs / 1000).toFixed(1)}s buffered`;
    const activeDelayValue = $('activeDelayValue');
    if (activeDelayValue) activeDelayValue.textContent = `${Math.max(0, Math.round((data.targetDelayMs || 0) / 1000))}s`;

    const stateEl = $('bufferState');
    if (stateEl) {
        stateEl.textContent = data.state;
        stateEl.className = `buffer-state ${String(data.state || '').toLowerCase()}`;
    }

    const bt = $('bufferTarget');
    if (bt) {
        if (data.state === 'DELAYED')        bt.textContent = `Active delay: ${(data.targetDelayMs / 1000).toFixed(1)}s`;
        else if (data.armedDelayMs > 0)      bt.textContent = `Loading: ${(data.armedDelayMs / 1000).toFixed(1)}s`;
        else                                 bt.textContent = `Ready for instant delay`;
    }

    if (skipToLiveBtn) skipToLiveBtn.style.display = data.state === 'DELAYED' ? 'block' : 'none';

    if (currentArmedDelayMs > 0) {
        const canApply = data.bufferedDurationMs >= currentArmedDelayMs - 1000;
        updateApplyButtonState(canApply, data.bufferedDurationMs);
    }
};

async function refreshDestsCount() {
    const destsCountEl = $('destsCount');
    const outputHealthList = $('outputHealthList');
    if (!destsCountEl) return;
    try {
        const dests = await window.api.getDestinations();
        if (!Array.isArray(dests)) return;
        const enabled = dests.filter((d) => d.enabled).length;
        let text;
        if (dests.length === 0)       text = 'No destinations — click to add';
        else if (enabled === 0)       text = `${dests.length} destination${dests.length !== 1 ? 's' : ''} · all disabled`;
        else                          text = `Streaming to ${enabled} destination${enabled !== 1 ? 's' : ''}`;

        // While OBS is publishing, report actual forwarder health instead of
        // the configured count (covers Twitch auto-forward, which isn't a
        // configured destination at all).
        const health = window.api.getForwarderHealth ? await window.api.getForwarderHealth() : null;
        const obsCheck = $('setupObsCheck');
        if (health && statusBadge.classList.contains('running') && !health.streamingActive) {
            const dot = $('connectionDot');
            const state = $('connectionState');
            const detail = $('connectionDetail');
            if (dot) dot.className = 'is-running';
            if (state) state.textContent = 'Waiting for OBS';
            if (detail) detail.textContent = 'The console is ready for an incoming OBS stream.';
            if (obsCheck) obsCheck.classList.remove('is-complete');
        } else if (health && health.streamingActive && obsCheck) {
            obsCheck.classList.add('is-complete');
        }
        if (health && health.streamingActive && Array.isArray(health.forwarders) && health.forwarders.length > 0) {
            const by = (s) => health.forwarders.filter((f) => f.state === s).length;
            const failed = by('failed');
            const retrying = by('reconnecting') + by('connecting');
            const live = by('connected');
            if (failed > 0)        text = `${failed} output${failed !== 1 ? 's' : ''} need attention`;
            else if (retrying > 0) text = `${retrying} output${retrying !== 1 ? 's' : ''} reconnecting`;
            else                   text = `Live on ${live} destination${live !== 1 ? 's' : ''}`;

            const problem = health.forwarders.find((f) => f.state === 'failed' || f.state === 'reconnecting' || f.state === 'connecting');
            if (problem) {
                const dot = $('connectionDot');
                const state = $('connectionState');
                const detail = $('connectionDetail');
                if (dot) dot.className = 'has-warning';
                if (state) state.textContent = `${problem.name || 'Output'} ${problem.state === 'failed' ? 'failed' : 'reconnecting'}`;
                if (detail) detail.textContent = problem.lastError || 'AntiSnipe is retrying this destination automatically.';
            }
        }
        destsCountEl.textContent = text;

        if (outputHealthList) {
            outputHealthList.innerHTML = '';
            let rows = [];
            if (health && health.streamingActive && Array.isArray(health.forwarders) && health.forwarders.length > 0) {
                rows = health.forwarders.map((forwarder) => ({
                    name: forwarder.name || 'Stream output',
                    state: forwarder.state || 'connecting',
                    detail: forwarder.lastError || (forwarder.state === 'connected' ? 'Receiving the protected feed' : 'AntiSnipe is retrying automatically'),
                }));
            } else {
                rows = dests.filter((destination) => destination.enabled).map((destination) => ({
                    name: destination.name || destination.platform || 'Stream output',
                    state: statusBadge.classList.contains('running') ? 'ready' : 'stopped',
                    detail: statusBadge.classList.contains('running') ? 'Ready when OBS starts streaming' : 'Start the console to enable this output',
                }));
            }

            if (rows.length === 0) {
                const empty = document.createElement('div');
                empty.className = 'output-empty';
                const dot = document.createElement('i');
                const copy = document.createElement('span');
                const title = document.createElement('strong');
                const detail = document.createElement('small');
                title.textContent = statusBadge.classList.contains('running') ? 'Waiting for OBS' : 'Outputs are idle';
                detail.textContent = 'Your primary OBS output and added destinations appear here.';
                copy.append(title, detail);
                empty.append(dot, copy);
                outputHealthList.appendChild(empty);
            } else {
                rows.forEach((row) => {
                    const item = document.createElement('div');
                    item.className = 'output-health-row';
                    const dot = document.createElement('i');
                    dot.className = row.state;
                    const copy = document.createElement('span');
                    const title = document.createElement('strong');
                    const detail = document.createElement('small');
                    const state = document.createElement('b');
                    title.textContent = row.name;
                    detail.textContent = row.detail;
                    state.textContent = row.state === 'connected' ? 'Live' : row.state;
                    copy.append(title, detail);
                    item.append(dot, copy, state);
                    outputHealthList.appendChild(item);
                });
            }
        }

        const outputCheck = $('setupOutputCheck');
        if (outputCheck) outputCheck.classList.toggle('is-complete', enabled > 0 || !!(health && health.streamingActive));
    } catch (_) { /* server not up yet */ }
}

let refreshInterval = setInterval(() => { refreshDelay(); refreshDestsCount(); }, 3000);
window.addEventListener('beforeunload', () => {
    if (refreshInterval) { clearInterval(refreshInterval); refreshInterval = null; }
    if (logFlushTimeout) { clearTimeout(logFlushTimeout); logFlushTimeout = null; }
});

// ─── Settings panel ────────────────────────────────────────────────────────
function loadSettings() {
    try {
        const raw = localStorage.getItem('obsDelay:settings');
        if (!raw) return;
        const s = JSON.parse(raw);
        if (s.autostart && autostart) autostart.checked = true;
    } catch (e) { console.warn('Failed to load settings', e); }
}
function saveSettings() {
    if (!autostart) return;
    localStorage.setItem('obsDelay:settings', JSON.stringify({ autostart: autostart.checked }));
}
if (autostart) autostart.addEventListener('change', saveSettings);

if (toggleLogBtn) toggleLogBtn.addEventListener('click', () => { if (logEl) logEl.value = ''; });

if (toggleLogCollapse) {
    toggleLogCollapse.onclick = () => {
        logContainer.classList.toggle('open');
        logIcon.textContent = logContainer.classList.contains('open') ? '▴' : '▾';
    };
}

const toggleSettingsBtn = $('toggleSettings');
const settingsPanel = $('settingsPanel');
const settingsChevron = $('settingsChevron');
if (toggleSettingsBtn && settingsPanel) {
    toggleSettingsBtn.onclick = () => {
        const isHidden = settingsPanel.style.display === 'none';
        settingsPanel.style.display = isHidden ? 'flex' : 'none';
        if (settingsChevron) settingsChevron.innerHTML = isHidden ? '&#9652;' : '&#9662;';
    };
}

const destsCard = $('destsCard');    // single, prominent multistream entry point
if (destsCard) destsCard.onclick = () => window.api.openDestinations().catch(console.error);

// ── Migration toast ────────────────────────────────────────────────────────
window.onMigrationComplete = function ({ destinationsCount }) {
    if (!destinationsCount) return;

    const imported = `${destinationsCount} destination${destinationsCount !== 1 ? 's' : ''}`;

    const toast = document.getElementById('migrationToast');
    if (toast) {
        toast.querySelector ? null : void 0;
        // Update text to reflect exactly what was found
        toast.textContent = `✓  Carried over from previous version: ${imported}`;
        toast.style.display = 'block';
        // Auto-dismiss after 5 seconds
        setTimeout(() => {
            toast.style.transition = 'opacity 0.4s ease';
            toast.style.opacity = '0';
            setTimeout(() => { toast.style.display = 'none'; toast.style.opacity = '1'; }, 400);
        }, 5000);
    }

    appendLog(`[Migration] Imported from previous AntiSnipe installation — ${imported}\n`);
};

window.addEventListener('DOMContentLoaded', async () => {
    loadTheme();
    loadCustomIcon();
    loadSettings();
    loadPresets();

    showWelcomeOnFirstRun();

    if (autostart && autostart.checked) setTimeout(startServer, 1000);

    await Promise.all([refreshDelay(), refreshDestsCount()]);

    const overlay = document.getElementById('loadingOverlay');
    if (overlay) {
        overlay.classList.add('hidden');
        setTimeout(() => overlay.remove(), 250);
    }
});

// ─── Setup modal ───────────────────────────────────────────────────────────
const setupModal   = $('setupModal');
const openSetupBtn = $('openSetup');
const closeSetupBtn = $('closeSetupModal');
const nextStepBtn  = $('nextStep');
const prevStepBtn  = $('prevStep');
const finishSetupBtn = $('finishSetup');
const steps = document.querySelectorAll('.setup-step');
const dots  = document.querySelectorAll('.dot');
let currentStep = 1;

function goToStep(s) {
    currentStep = s;
    steps.forEach((step) => step.classList.remove('active'));
    const targetStep = document.querySelector(`.setup-step[data-step="${s}"]`);
    if (targetStep) targetStep.classList.add('active');
    dots.forEach((dot, i) => { dot.classList.toggle('active', i === s - 1); });
    if (prevStepBtn) prevStepBtn.disabled = s === 1;
    if (nextStepBtn) nextStepBtn.style.display = s === steps.length ? 'none' : 'block';
}
window.goToStep = goToStep;

function dismissSetupModal() {
    setupModal.style.display = 'none';
    localStorage.setItem('antiSnipe:setupComplete', 'true');
}

if (openSetupBtn) openSetupBtn.onclick = () => {
    if (!welcomePanel) return;
    welcomePanel.style.display = 'block';
    welcomePanel.scrollIntoView({ behavior: 'smooth', block: 'start' });
};
if (closeSetupBtn)  closeSetupBtn.onclick  = dismissSetupModal;
if (nextStepBtn)    nextStepBtn.onclick    = () => { if (currentStep < steps.length) goToStep(currentStep + 1); };
if (prevStepBtn)    prevStepBtn.onclick    = () => { if (currentStep > 1) goToStep(currentStep - 1); };
if (finishSetupBtn) finishSetupBtn.onclick = dismissSetupModal;
if (setupModal)     setupModal.onclick     = (e) => { if (e.target === setupModal) dismissSetupModal(); };

// ─── Welcome panel (first-run inline guide) ────────────────────────────────
// Two-flag dismiss: writes BOTH the new welcomeComplete and the legacy
// setupComplete flag, so an existing user upgrading later never sees the
// panel reappear.
const welcomePanel       = $('welcomePanel');
const welcomeDismissBtn  = $('welcomeDismiss');
const welcomeFinishBtn   = $('welcomeFinish');

// Either flag hides the panel: setupComplete is the legacy one.
function showWelcomeOnFirstRun() {
    const seen = localStorage.getItem('antiSnipe:setupComplete') === 'true'
              || localStorage.getItem('antiSnipe:welcomeComplete') === 'true';
    if (!seen && welcomePanel) welcomePanel.style.display = 'flex';
}

function dismissWelcomePanel() {
    if (welcomePanel) welcomePanel.style.display = 'none';
    localStorage.setItem('antiSnipe:welcomeComplete', 'true');
    localStorage.setItem('antiSnipe:setupComplete', 'true');
}

if (welcomeDismissBtn) welcomeDismissBtn.onclick = dismissWelcomePanel;
if (welcomeFinishBtn)  welcomeFinishBtn.onclick  = dismissWelcomePanel;

document.querySelectorAll('.copy-btn, .copy-inline').forEach((btn) => {
    btn.onclick = async () => {
        const targetId = btn.getAttribute('data-target');
        const input = $(targetId);
        if (!input) return;
        try {
            await navigator.clipboard.writeText(input.value);
            const originalText = btn.textContent;
            btn.textContent = 'Copied!';
            setTimeout(() => { btn.textContent = originalText; }, 2000);
        } catch (err) {
            input.select();
            try { document.execCommand('copy'); } catch (_) {}
        }
    };
});

// ─── Theme / Appearance modal ──────────────────────────────────────────────
{
    const _themeModal    = $('themeModal');
    const _openThemeBtn  = $('openTheme');
    const _closeThemeBtn = $('closeThemeModal');
    const _applyThemeBtn = $('applyThemeBtn');
    const _importToggle  = $('importToggle');
    const _importSection = $('importSection');
    const _importChevron = $('importToggleChevron');

    if (_openThemeBtn) {
        _openThemeBtn.onclick = () => {
            renderThemeCards();
            loadCustomIcon();
            _themeModal.style.display = 'flex';
        };
    }
    if (_closeThemeBtn) _closeThemeBtn.onclick = () => { _themeModal.style.display = 'none'; };
    if (_themeModal)    _themeModal.onclick    = (e) => { if (e.target === _themeModal) _themeModal.style.display = 'none'; };
    if (_applyThemeBtn) _applyThemeBtn.onclick = () => handleApplyTheme();

    // The new "Paste" button reads from system clipboard via Tauri (avoids
    // the WebView's stricter clipboard permission dialog).
    const _pasteBtn = $('pasteFromClipboardBtn');
    if (_pasteBtn) {
        _pasteBtn.onclick = async () => {
            try {
                const text = await window.api.readClipboardText();
                const ta = $('themeCodeInput');
                if (ta && typeof text === 'string') {
                    ta.value = text.trim();
                    updatePastePreview(ta.value);
                }
            } catch (e) {
                console.warn('[theme] clipboard read failed', e);
            }
        };
    }
    // Live preview as the user types/pastes.
    const _ta = $('themeCodeInput');
    if (_ta) {
        _ta.addEventListener('input', () => updatePastePreview(_ta.value));
    }
    if (_importToggle && _importSection) {
        _importToggle.onclick = () => {
            const open = _importSection.style.display !== 'none';
            _importSection.style.display = open ? 'none' : 'block';
            if (_importChevron) _importChevron.innerHTML = open ? '&#9662;' : '&#9652;';
        };
    }

    const _changeIconBtn = $('changeIconBtn');
    const _resetIconBtn  = $('resetIconBtn');
    if (_changeIconBtn) _changeIconBtn.onclick = () => handleChangeIcon();
    if (_resetIconBtn)  _resetIconBtn.onclick  = () => handleResetIcon();
}

// ─── App version ────────────────────────────────────────────────────────────
const appVersion = $('appVersion');
if (appVersion && window.api.getAppVersion) {
    Promise.resolve(window.api.getAppVersion()).then((v) => { if (v) appVersion.textContent = `v${v}`; }).catch(() => {});
}

// ─── Troubleshooting ───────────────────────────────────────────────────────────
const openLogBtn = $('openLogBtn');

if (openLogBtn) openLogBtn.onclick = () => window.api.openLogFile();
// ───────────────────────────────────────────────────────────────────────────
// Destinations Modal (inline — ported from destinations-renderer.js)
// ───────────────────────────────────────────────────────────────────────────
(function () {
    const PLATFORM_SERVERS = {
        twitch:  'rtmp://live.twitch.tv/app',
        youtube: 'rtmp://a.rtmp.youtube.com/live2',
        kick:    'rtmps://fa723fc1b171.global-contribute.live-video.net:443/app',
        custom:  '',
    };
    const PLATFORM_LABELS = {
        twitch: 'Twitch', youtube: 'YouTube', kick: 'Kick',
        custom: 'Custom',
    };
    const PLATFORM_COLORS = {
        twitch: '#9146FF', youtube: '#FF0000', kick: '#53FC18',
        custom: '#C84B11',
    };

    const revealedKeys = new Set();
    const pendingDelete = new Set();
    let currentDests = [];
    let editingDestinationId = null;
    let lastServerInfo = null;

    // destinationId → forwarder health (+ computed kbps), refreshed by poll
    let forwarderHealth = {};
    let healthStreamingActive = false;
    const prevBytesSample = {};

    async function refreshForwarderHealth() {
        const res = window.api.getForwarderHealth ? await window.api.getForwarderHealth() : null;
        const map = {};
        healthStreamingActive = !!(res && res.streamingActive);
        if (res && Array.isArray(res.forwarders)) {
            const now = Date.now();
            for (const f of res.forwarders) {
                // Outbound bitrate from bytesSent delta between polls.
                // (Δbytes × 8) / Δms = kbit/s.
                let kbps = null;
                const prev = prevBytesSample[f.destinationId];
                if (prev && now > prev.t && f.bytesSent >= prev.bytes) {
                    kbps = Math.round(((f.bytesSent - prev.bytes) * 8) / (now - prev.t));
                }
                prevBytesSample[f.destinationId] = { bytes: f.bytesSent, t: now };
                map[f.destinationId] = { ...f, kbps };
            }
        }
        forwarderHealth = map;
    }

    function formatKbps(kbps) {
        if (kbps == null || kbps <= 0) return '';
        return kbps >= 1000 ? `${(kbps / 1000).toFixed(1)} Mbps` : `${kbps} kbps`;
    }

    function healthMarkup(h) {
        const retries = h.restarts > 0 ? ` · ${h.restarts} restart${h.restarts !== 1 ? 's' : ''}` : '';
        const errTitle = h.lastError ? ` title="${escapeHtml(h.lastError)}"` : '';
        switch (h.state) {
            case 'connected': {
                const rate = formatKbps(h.kbps);
                return `<div class="dest-health connected"${errTitle}><span class="hdot"></span>Live${rate ? ' · ' + rate : ''}${retries}</div>`;
            }
            case 'connecting':
                return `<div class="dest-health connecting"><span class="hdot"></span>Connecting…</div>`;
            case 'reconnecting':
                return `<div class="dest-health reconnecting"${errTitle}><span class="hdot"></span>Reconnecting…${retries}</div>`;
            case 'failed':
                return `<div class="dest-health failed"${errTitle}><span class="hdot"></span>Failed${h.lastError ? ' — ' + escapeHtml(h.lastError) : ''}</div>`;
            case 'stopped':
            default:
                return `<div class="dest-health"><span class="hdot"></span>Stopped</div>`;
        }
    }

    function healthLineFor(dest) {
        const h = forwarderHealth[dest.id];
        if (h) return healthMarkup(h);
        // Streaming, destination enabled, but no forwarder for it —
        // destinations added mid-stream start on the next stream.
        if (healthStreamingActive && dest.enabled) {
            return `<div class="dest-health"><span class="hdot"></span>Starts next stream</div>`;
        }
        return '';
    }

    function escapeHtml(s) {
        return String(s == null ? '' : s)
            .replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;')
            .replaceAll('"', '&quot;').replaceAll("'", '&#039;');
    }

    async function fetchServerInfo() {
        try {
            const result = window.api && window.api.getServerInfo
                ? await window.api.getServerInfo()
                : { ok: false };
            if (!result.ok) return;
            const info = result.value;
            lastServerInfo = info;
        } catch (_) {}
    }

    function maskKey(key) {
        if (!key || key.length <= 4) return '••••';
        return '••••' + key.slice(-4);
    }
    function defaultAudioMode(platform) {
        return platform === 'twitch' ? 'preserve' : 'track1';
    }
    function audioModeLabel(mode) {
        switch (mode) {
            case 'preserve': return 'Audio: preserve split tracks';
            case 'track2': return 'Audio: VOD-safe ingest';
            case 'track1':
            default: return 'Audio: OBS Track 1 (live mix)';
        }
    }
    function showError(msg) {
        const el = document.getElementById('destsErrorMsg');
        if (el) { el.textContent = msg; el.style.display = 'block'; }
        const list = document.getElementById('destsList');
        if (list) list.innerHTML = '';
    }
    function clearError() {
        const el = document.getElementById('destsErrorMsg');
        if (el) el.style.display = 'none';
    }

    function setAddError(msg) {
        const addError = document.getElementById('addError');
        if (!addError) return;
        if (msg) {
            addError.textContent = msg;
            addError.style.display = 'block';
        } else {
            addError.textContent = '';
            addError.style.display = 'none';
        }
    }

    function knownPlatform(platform) {
        return Object.prototype.hasOwnProperty.call(PLATFORM_SERVERS, platform);
    }

    function editablePlatformFor(dest) {
        if (!knownPlatform(dest.platform)) return 'custom';
        const defaultServer = PLATFORM_SERVERS[dest.platform];
        if (dest.platform !== 'custom' && dest.platform !== 'kick'
            && defaultServer && dest.rtmpServer && dest.rtmpServer !== defaultServer) {
            return 'custom';
        }
        return dest.platform;
    }

    function resetDestinationForm() {
        editingDestinationId = null;
        const label = document.getElementById('destinationFormLabel');
        const addBtn = document.getElementById('addBtn');
        const cancelBtn = document.getElementById('cancelEditBtn');
        const nameEl = document.getElementById('destName');
        const keyEl = document.getElementById('streamKey');
        const rtmpEl = document.getElementById('rtmpServer');
        const platformSel = document.getElementById('platform');

        if (label) label.textContent = 'Add Destination';
        if (addBtn) addBtn.textContent = '+ Add Destination';
        if (cancelBtn) cancelBtn.style.display = 'none';
        if (nameEl) nameEl.value = '';
        if (keyEl) keyEl.value = '';
        if (rtmpEl) rtmpEl.value = '';
        if (platformSel) {
            platformSel.value = 'twitch';
            updateFormForPlatform(platformSel.value);
        }
        setAddError('');
    }

    function enterEditMode(dest) {
        editingDestinationId = dest.id;
        const label = document.getElementById('destinationFormLabel');
        const addBtn = document.getElementById('addBtn');
        const cancelBtn = document.getElementById('cancelEditBtn');
        const nameEl = document.getElementById('destName');
        const keyEl = document.getElementById('streamKey');
        const rtmpEl = document.getElementById('rtmpServer');
        const platformSel = document.getElementById('platform');
        const audioModeEl = document.getElementById('audioMode');

        const platform = editablePlatformFor(dest);
        if (label) label.textContent = `Edit ${dest.name || PLATFORM_LABELS[dest.platform] || 'Destination'}`;
        if (addBtn) addBtn.textContent = 'Save Changes';
        if (cancelBtn) cancelBtn.style.display = 'block';
        if (platformSel) {
            platformSel.value = platform;
            updateFormForPlatform(platform);
        }
        if (nameEl) nameEl.value = dest.name || '';
        if (keyEl) keyEl.value = dest.streamKey || '';
        if (rtmpEl) rtmpEl.value = dest.rtmpServer || '';
        if (audioModeEl) audioModeEl.value = dest.audioMode || defaultAudioMode(platform);
        setAddError('');

        const addSection = document.querySelector('.add-section');
        if (addSection) addSection.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
    }

    async function loadAndRender() {
        try {
            const result = await window.api.getDestinations();
            if (!Array.isArray(result)) { showError('Server not running — start AntiSnipe first.'); return; }
            await fetchServerInfo();
            await refreshForwarderHealth();
            clearError();
            currentDests = result;
            renderList(result);
        } catch (_) {
            showError('Could not connect to server. Start AntiSnipe first.');
        }
    }

    function renderList(dests) {
        const container = document.getElementById('destsList');
        if (!container) return;

        // The implicit Twitch auto-forward (OBS stream key) isn't a configured
        // destination, but while it's running it deserves a status row too.
        const autoTwitch = forwarderHealth['auto_twitch'];

        if (dests.length === 0 && !autoTwitch) {
            container.innerHTML = `
                <div class="empty-state">
                    <div class="empty-icon">📡</div>
                    <div class="empty-title">No destinations yet</div>
                    <div class="empty-sub">Add a platform below to start multistreaming</div>
                </div>`;
            return;
        }

        container.innerHTML = '';

        if (autoTwitch) {
            const row = document.createElement('div');
            row.className = 'dest-row';
            row.innerHTML = `
                <div class="platform-strip" style="background:${PLATFORM_COLORS.twitch}"></div>
                <div class="dest-inner">
                    <div class="dest-main">
                        <div class="dest-name">Twitch (auto-forward)</div>
                        <div class="dest-server">Using your OBS stream key</div>
                        ${healthMarkup(autoTwitch)}
                    </div>
                </div>`;
            container.appendChild(row);
        }
        dests.forEach((dest) => {
            const row = document.createElement('div');
            row.className = 'dest-row' + (dest.enabled ? '' : ' disabled');
            row.dataset.id = dest.id;

            const isRevealed = revealedKeys.has(dest.id);
            const stripColor = PLATFORM_COLORS[dest.platform] || PLATFORM_COLORS.custom;
            const displayName = dest.name || PLATFORM_LABELS[dest.platform] || 'Custom';
            const isConfirm  = pendingDelete.has(dest.id);
            const audioMode = dest.audioMode || defaultAudioMode(dest.platform);
            const helperLine = audioMode === 'track2'
                ? `<div class="dest-server">${escapeHtml((lastServerInfo && lastServerInfo.vodSafeLabel) || 'Waiting for OBS helper')}</div>`
                : '';

            const keySection = `<div class="dest-key-row">
                     <span class="dest-key">${isRevealed ? escapeHtml(dest.streamKey) : maskKey(dest.streamKey)}</span>
                     <button class="key-toggle" data-id="${escapeHtml(dest.id)}" title="${isRevealed ? 'Hide' : 'Show'} key">${isRevealed ? '🙈' : '👁'}</button>
                   </div>`;

            row.innerHTML = `
                <div class="platform-strip" style="background:${stripColor}"></div>
                <div class="dest-inner">
                    <div class="dest-main">
                        <div class="dest-name">${escapeHtml(displayName)}</div>
                        <div class="dest-server">${escapeHtml(dest.rtmpServer)}</div>
                        <div class="dest-server">${escapeHtml(audioModeLabel(audioMode))}</div>
                        ${helperLine}
                        ${healthLineFor(dest)}
                        ${keySection}
                    </div>
                    <div class="dest-actions">
                        <button class="edit-btn" data-id="${escapeHtml(dest.id)}" title="Edit destination">Edit</button>
                        <button class="d-toggle ${dest.enabled ? 'on' : ''}" data-id="${escapeHtml(dest.id)}" data-enabled="${dest.enabled}" title="${dest.enabled ? 'Disable' : 'Enable'}"></button>
                        <button class="delete-btn ${isConfirm ? 'confirm' : ''}" data-id="${escapeHtml(dest.id)}" title="Remove">${isConfirm ? 'Delete?' : '✕'}</button>
                    </div>
                </div>`;
            container.appendChild(row);
        });

        container.querySelectorAll('.edit-btn').forEach((btn) => {
            btn.onclick = () => {
                const dest = currentDests.find((d) => d.id === btn.dataset.id);
                if (!dest) return;
                pendingDelete.delete(dest.id);
                enterEditMode(dest);
                renderList(currentDests);
            };
        });
        container.querySelectorAll('.key-toggle').forEach((btn) => {
            btn.onclick = () => {
                const id = btn.dataset.id;
                if (revealedKeys.has(id)) revealedKeys.delete(id); else revealedKeys.add(id);
                loadAndRender();
            };
        });
        container.querySelectorAll('.d-toggle').forEach((btn) => {
            btn.onclick = async () => {
                const enabled = btn.dataset.enabled === 'true';
                await window.api.updateDestination(btn.dataset.id, { enabled: !enabled });
                await loadAndRender();
            };
        });
        container.querySelectorAll('.delete-btn').forEach((btn) => {
            btn.onclick = async () => {
                const id = btn.dataset.id;
                if (pendingDelete.has(id)) {
                    pendingDelete.delete(id);
                    revealedKeys.delete(id);
                    if (editingDestinationId === id) resetDestinationForm();
                    await window.api.removeDestination(id);
                    await loadAndRender();
                } else {
                    pendingDelete.add(id);
                    renderList(dests);
                    setTimeout(() => {
                        if (pendingDelete.has(id)) { pendingDelete.delete(id); loadAndRender(); }
                    }, 3000);
                }
            };
        });
    }

    function updateFormForPlatform(platform) {
        const customRow     = document.getElementById('customServerRow');
        const hint          = document.getElementById('rtmpHint');
        const rtmpEl        = document.getElementById('rtmpServer');
        const audioModeSel  = document.getElementById('audioMode');
        const audioModeHint = document.getElementById('audioModeHint');

        const usesEditableServer = platform === 'custom' || platform === 'kick';

        if (customRow) customRow.style.display = usesEditableServer ? 'flex' : 'none';
        if (platform === 'kick' && rtmpEl && !rtmpEl.value) {
            rtmpEl.value = PLATFORM_SERVERS.kick;
        }

        if (hint) {
            hint.textContent = platform === 'kick' ? 'Default shown below — paste the Server URL from your Kick dashboard if it differs'
                : platform === 'custom' ? 'Enter your RTMP server URL below'
                : (PLATFORM_SERVERS[platform] || '');
        }
        if (audioModeSel) {
            audioModeSel.value = defaultAudioMode(platform);
            const preserveOption = audioModeSel.querySelector('option[value="preserve"]');
            if (preserveOption) preserveOption.disabled = platform !== 'twitch';
        }
        if (audioModeHint) {
            audioModeHint.textContent = platform === 'twitch'
                ? 'Twitch keeps OBS split/VOD-track audio.'
                : 'For no-music output, send a second OBS/plugin output to rtmp://127.0.0.1:1936/vodsafe and choose VOD-safe ingest.';
        }
    }

    function wireModal() {
        const platformSel = document.getElementById('platform');
        const addBtn      = document.getElementById('addBtn');
        const cancelBtn   = document.getElementById('cancelEditBtn');
        const closeBtnM   = document.getElementById('closeDestsModal');
        const modal       = document.getElementById('destinationsModal');

        if (platformSel) {
            platformSel.addEventListener('change', () => updateFormForPlatform(platformSel.value));
            updateFormForPlatform(platformSel.value);
        }

        if (addBtn) addBtn.addEventListener('click', async () => {
            const platform     = platformSel.value;
            const streamKeyEl  = document.getElementById('streamKey');
            const streamKey    = streamKeyEl.value.trim();
            const customServer = document.getElementById('rtmpServer') ? document.getElementById('rtmpServer').value.trim() : '';
            const destNameVal  = document.getElementById('destName')   ? document.getElementById('destName').value.trim()   : '';
            const addError     = document.getElementById('addError');
            const audioModeEl  = document.getElementById('audioMode');
            const audioMode    = audioModeEl ? audioModeEl.value : defaultAudioMode(platform);

            if (!streamKey) {
                setAddError('Stream key is required.');
                return;
            }
            const usesEditableServer = platform === 'custom' || platform === 'kick';
            const rtmpServer = usesEditableServer ? customServer : PLATFORM_SERVERS[platform];
            if (!rtmpServer) {
                setAddError('RTMP server URL is required.');
                return;
            }
            setAddError('');

            const name = destNameVal || (platform === 'custom'
                ? (customServer.split('/').pop() || 'Custom')
                : PLATFORM_LABELS[platform]);

            const payload = { platform, name, rtmpServer, streamKey, audioMode };
            const result = editingDestinationId
                ? await window.api.updateDestination(editingDestinationId, payload)
                : await window.api.addDestination({ ...payload, enabled: true });
            if (result && result.ok) {
                resetDestinationForm();
                await loadAndRender();
            } else if (addError) {
                setAddError((result && result.error) ? result.error : (editingDestinationId ? 'Failed to update destination.' : 'Failed to add destination.'));
            }
        });

        if (cancelBtn) cancelBtn.addEventListener('click', resetDestinationForm);

        if (closeBtnM) closeBtnM.addEventListener('click', () => { resetDestinationForm(); modal.style.display = 'none'; });
        if (modal)     modal.addEventListener('click', (e) => { if (e.target === modal) { resetDestinationForm(); modal.style.display = 'none'; } });
    }

    window.loadDestinationsUi = async function () {
        await fetchServerInfo();
        await loadAndRender();
        refreshDestsCount();
    };

    window.addEventListener('DOMContentLoaded', wireModal);

    // Keep health badges live while the modal is open. renderList only
    // redraws the list container — the add/edit form below it is untouched.
    setInterval(async () => {
        const modal = document.getElementById('destinationsModal');
        if (!modal || modal.style.display !== 'flex') return;
        await refreshForwarderHealth();
        renderList(currentDests);
    }, 3000);
})();
