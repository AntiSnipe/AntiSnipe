/**
 * AntiSnipe theme validator + contrast checker.
 *
 * Pure functions. No I/O.
 *
 * Exports both via window.AntiSnipeThemeValidator (browser/Tauri) and module.exports (Node/Next.js).
 */
(function (root, factory) {
  if (typeof module === 'object' && module.exports) {
    module.exports = factory();
  } else {
    root.AntiSnipeThemeValidator = factory();
  }
})(typeof self !== 'undefined' ? self : this, function () {
  'use strict';

  var ALLOWED_MODES = ['retro', 'flat', 'glass', 'brutal', 'minimal'];
  var ALLOWED_FONTS = ['Roboto Slab', 'Inter', 'Georgia', 'Space Mono', 'JetBrains Mono'];
  var REQUIRED_COLORS = [
    'bg', 'surface', 'surfaceDeep',
    'text', 'textMid', 'textMuted',
    'accent', 'accentDark',
    'success', 'warning', 'danger'
  ];
  var HEX_RE = /^#[0-9a-fA-F]{6}$/;

  // WCAG-required contrast pairs (textColor, bgColor, minRatio, label)
  var CONTRAST_PAIRS = [
    ['text', 'bg', 4.5, 'text on background'],
    ['text', 'surface', 4.5, 'text on surface'],
    ['accent', 'bg', 3.0, 'accent on background'],
    ['textMuted', 'surface', 3.0, 'muted text on surface']
  ];

  function hexToRgb(hex) {
    return [
      parseInt(hex.slice(1, 3), 16),
      parseInt(hex.slice(3, 5), 16),
      parseInt(hex.slice(5, 7), 16)
    ];
  }

  // Relative luminance per WCAG 2.1
  function relLuminance(hex) {
    var rgb = hexToRgb(hex).map(function (c) {
      var s = c / 255;
      return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
    });
    return 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
  }

  function contrastRatio(hex1, hex2) {
    var l1 = relLuminance(hex1);
    var l2 = relLuminance(hex2);
    var lighter = Math.max(l1, l2);
    var darker = Math.min(l1, l2);
    return (lighter + 0.05) / (darker + 0.05);
  }

  /**
   * Run all WCAG contrast checks against a colors object.
   * Returns an array of { pair, fg, bg, ratio, required, ok, label }.
   */
  function checkContrast(colors) {
    return CONTRAST_PAIRS.map(function (p) {
      var fg = colors[p[0]];
      var bg = colors[p[1]];
      var ratio = (fg && bg && HEX_RE.test(fg) && HEX_RE.test(bg))
        ? contrastRatio(fg, bg)
        : 0;
      return {
        pair: p[0] + '/' + p[1],
        fg: fg, bg: bg,
        ratio: Math.round(ratio * 100) / 100,
        required: p[2],
        ok: ratio >= p[2],
        label: p[3]
      };
    });
  }

  /**
   * Validate a theme object. Returns { ok: boolean, errors: string[], theme: object|null }.
   * If `strict` is true, contrast failures are errors. Otherwise, only schema errors.
   */
  function validate(theme, opts) {
    var errors = [];
    var strict = !opts || opts.strict !== false;  // default strict

    if (!theme || typeof theme !== 'object') {
      return { ok: false, errors: ['Theme is not an object'], theme: null };
    }
    if (theme.v !== 2) {
      errors.push('Schema version must be 2 (got ' + JSON.stringify(theme.v) + ')');
    }
    if (ALLOWED_MODES.indexOf(theme.mode) === -1) {
      errors.push('Mode must be one of: ' + ALLOWED_MODES.join(', '));
    }
    if (!theme.colors || typeof theme.colors !== 'object') {
      errors.push('Missing colors object');
    } else {
      REQUIRED_COLORS.forEach(function (k) {
        var v = theme.colors[k];
        if (typeof v !== 'string') {
          errors.push('Missing color: ' + k);
        } else if (!HEX_RE.test(v)) {
          errors.push('Invalid hex for ' + k + ': ' + v);
        }
      });
    }
    if (typeof theme.font !== 'string' || ALLOWED_FONTS.indexOf(theme.font) === -1) {
      errors.push('Font must be one of: ' + ALLOWED_FONTS.join(', '));
    }
    if (typeof theme.radius !== 'number' || theme.radius < 0 || theme.radius > 12) {
      errors.push('Radius must be a number between 0 and 12');
    }

    if (strict && errors.length === 0) {
      var checks = checkContrast(theme.colors);
      checks.forEach(function (c) {
        if (!c.ok) {
          errors.push(
            'Contrast too low (' + c.label + '): ' +
            c.ratio + ' — needs at least ' + c.required
          );
        }
      });
    }

    return { ok: errors.length === 0, errors: errors, theme: errors.length === 0 ? theme : null };
  }

  /**
   * Migrate a v1 theme to v2. Returns the new theme. Pure function (no side effects).
   */
  function migrateV1(v1Theme) {
    if (!v1Theme || typeof v1Theme !== 'object') return null;
    if (v1Theme.v === 2) return v1Theme;
    if (v1Theme.v !== 1) return null;
    var c = v1Theme.colors || {};
    return {
      v: 2,
      mode: 'retro',
      colors: {
        bg: c.bg, surface: c.surface, surfaceDeep: c.surfaceDeep,
        text: c.brown, textMid: c.brownMid, textMuted: c.brownLight,
        accent: c.accent, accentDark: c.accentDark,
        success: c.success, warning: c.warning, danger: c.danger
      },
      font: typeof v1Theme.font === 'string' ? v1Theme.font : 'Roboto Slab',
      radius: typeof v1Theme.radius === 'number' ? v1Theme.radius : 3
    };
  }

  /**
   * Encode a theme to a base64 string suitable for clipboard transport.
   */
  function encode(theme) {
    var json = JSON.stringify(theme);
    if (typeof btoa === 'function') return btoa(json);
    return Buffer.from(json, 'utf8').toString('base64');
  }

  /**
   * Decode a base64 string back to a theme. Returns null if invalid.
   */
  function decode(b64) {
    try {
      var trimmed = String(b64).trim().replace(/\s+/g, '');
      var json = (typeof atob === 'function')
        ? atob(trimmed)
        : Buffer.from(trimmed, 'base64').toString('utf8');
      return JSON.parse(json);
    } catch (e) {
      return null;
    }
  }

  return {
    ALLOWED_MODES: ALLOWED_MODES,
    ALLOWED_FONTS: ALLOWED_FONTS,
    REQUIRED_COLORS: REQUIRED_COLORS,
    CONTRAST_PAIRS: CONTRAST_PAIRS,
    contrastRatio: contrastRatio,
    checkContrast: checkContrast,
    validate: validate,
    migrateV1: migrateV1,
    encode: encode,
    decode: decode
  };
});
