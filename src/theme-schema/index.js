/**
 * @antisnipe/theme-schema — main entry.
 *
 * Re-exports validator + the canonical preset list. Pure JS so it works in:
 *   • Next.js / TS (via "import { presets } from '@antisnipe/theme-schema'")
 *   • Tauri WebView (via <script src="theme-schema/index.js"> after validator.js)
 */
(function (root, factory) {
  if (typeof module === 'object' && module.exports) {
    module.exports = factory(require('./validator'), require('./presets.json'));
  } else {
    // Browser/Tauri: validator.js + presets.json must be loaded before this file.
    // We expose a single global namespace.
    root.AntiSnipeThemeSchema = factory(
      root.AntiSnipeThemeValidator,
      root.AntiSnipeThemePresets
    );
  }
})(typeof self !== 'undefined' ? self : this, function (validator, presetsData) {
  'use strict';

  if (!validator) {
    throw new Error('@antisnipe/theme-schema: validator dependency missing');
  }
  if (!presetsData) {
    throw new Error('@antisnipe/theme-schema: presets data missing');
  }

  var presets = presetsData.presets;

  function getPreset(id) {
    for (var i = 0; i < presets.length; i++) {
      if (presets[i].id === id) return presets[i];
    }
    return null;
  }

  function getDefaultPreset() {
    return getPreset('studio-light') || presets[0];
  }

  // Map old v1 preset ids → new canonical ids (used during v1→v2 migration).
  // Targets must exist in presets.json — the mapping only controls which
  // preset card highlights as active; migrated colors are stored separately.
  var V1_PRESET_MAP = {
    classic: 'studio-light',
    midnight: 'studio-dark',
    slate: 'studio-gray',
    neon: 'studio-dark'
  };

  function mapV1PresetId(oldId) {
    return V1_PRESET_MAP[oldId] || null;
  }

  // Convert a preset record to a full theme object (drops id/name/description).
  function presetToTheme(preset) {
    return {
      v: 2,
      mode: preset.mode,
      colors: Object.assign({}, preset.colors),
      font: preset.font,
      radius: preset.radius
    };
  }

  return {
    SCHEMA_VERSION: presetsData.schemaVersion,
    presets: presets,
    getPreset: getPreset,
    getDefaultPreset: getDefaultPreset,
    presetToTheme: presetToTheme,
    mapV1PresetId: mapV1PresetId,
    // Re-export validator surface so consumers only need one global.
    ALLOWED_MODES: validator.ALLOWED_MODES,
    ALLOWED_FONTS: validator.ALLOWED_FONTS,
    REQUIRED_COLORS: validator.REQUIRED_COLORS,
    CONTRAST_PAIRS: validator.CONTRAST_PAIRS,
    contrastRatio: validator.contrastRatio,
    checkContrast: validator.checkContrast,
    validate: validator.validate,
    migrateV1: validator.migrateV1,
    encode: validator.encode,
    decode: validator.decode
  };
});
