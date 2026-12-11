import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

for (const mode of ['500', '501', 'wrong', 'wrong-seq', 'wrong-target', 'incomplete', 'missing', 'multiple']) {
  test(`C10 runner with prior sample and ${mode}`, () => {
    const work = mkdtempSync(join(tmpdir(), 'argus-c10-'));
    try {
      const fixture = fileURLToPath(new URL('./c10-runner-fixture.mjs', import.meta.url));
      const result = spawnSync(process.execPath, [fixture, work, mode], { encoding: 'utf8', timeout: 45_000 });
      assert.ifError(result.error);
      const report = JSON.parse(readFileSync(join(work, 'regression-switches.json')));
      assert.deepEqual(report.errors, []);
      assert.equal(report.live_limit_ms, 500);
      assert.equal(report.publication[0].batch, 2);
      assert.equal(report.publication[0].deliveries, 1000);
      assert.equal(result.status, mode === '500' ? 0 : 1, result.stderr);
      if (mode === '501') assert.deepEqual(report.over_live_limit, [{ batch: 3, live_match_ms: 501 }]);
      if (mode === '500') assert.equal(report.publication[1].live_match_ms, 500);
      if (!['500', '501'].includes(mode)) {
        assert.deepEqual(report.over_live_limit, []);
        assert.match(result.stderr, /C10 sample/);
      }
    } finally {
      rmSync(work, { recursive: true });
    }
  });
}
