import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const worker = readFileSync(new URL('../extension/src/service-worker.js', import.meta.url), 'utf8');
const cleanup = worker.slice(worker.indexOf('async function closeCachedReportTab('), worker.indexOf('async function capture(tabId, job)'));
test('cached report cleanup releases only the matching media ownership without opening or closing a tab', async () => {
  for (const [role, key] of [['media', 'old'], ['media', 'new'], ['flight', 'event'], ['idle', null]]) {
    let owner = [role, key];
    const context = { reportKey: job => job.mediaKey, djiWorkspace: {
      release: async (role, key) => {
        if (owner[0] !== role || owner[1] !== key) return false;
        owner = ['idle', null];
        return true;
      },
    } };
    const close = vm.runInNewContext(cleanup + '\ncloseCachedReportTab', context);
    const result = await close({mediaKey:'old'});
    assert.equal(result.released, role === 'media' && key === 'old');
    assert.deepEqual(owner, result.released ? ['idle', null] : [role, key]);
    await assert.rejects(close({}), /标识/);
  }
});
