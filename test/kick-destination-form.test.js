const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');

const renderer = fs.readFileSync(
  path.join(__dirname, '..', 'src', 'renderer.js'),
  'utf8',
);

test('Kick destinations use an editable current RTMPS server default', () => {
  assert.match(
    renderer,
    /kick:\s+'rtmps:\/\/fa723fc1b171\.global-contribute\.live-video\.net:443\/app'/,
  );
  assert.match(
    renderer,
    /const usesEditableServer = platform === 'custom' \|\| platform === 'kick';/,
  );
  assert.match(
    renderer,
    /const rtmpServer = usesEditableServer \? customServer : PLATFORM_SERVERS\[platform\];/,
  );
});
