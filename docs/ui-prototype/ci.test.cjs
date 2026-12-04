const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const prototypeDir = __dirname;
const packageJson = JSON.parse(fs.readFileSync(path.join(prototypeDir, 'package.json'), 'utf8'));
const lockfile = JSON.parse(fs.readFileSync(path.join(prototypeDir, 'package-lock.json'), 'utf8'));
const workflow = fs.readFileSync(path.join(prototypeDir, '../../.github/workflows/browser-smoke.yml'), 'utf8');

assert.deepEqual(packageJson.devDependencies, {
  'axe-core': '4.14.1',
  playwright: '1.65.2',
});
assert.equal(packageJson.scripts.smoke, 'node smoke.cjs');
assert.equal(lockfile.lockfileVersion, 3);
assert.deepEqual(lockfile.packages[''].devDependencies, packageJson.devDependencies);

for (const required of [
  'docs/ui-prototype/**',
  '.github/workflows/browser-smoke.yml',
  'node-version: 24.11.1',
  'npm ci',
  'npx playwright install --with-deps chromium',
  'npm run smoke',
]) {
  assert.match(workflow, new RegExp(required.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')), `workflow must contain ${required}`);
}

console.log('AFM-97 browser CI configuration passed');
