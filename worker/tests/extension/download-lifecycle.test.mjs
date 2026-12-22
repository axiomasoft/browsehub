import test from 'node:test';
import assert from 'node:assert/strict';
import { handleOffscreenMessage } from '../../extension/offscreen.js';
import { _setTestState, abortActiveDownload, startDownloadJob } from '../../extension/background.js';

test('START_DOWNLOAD registers an AbortController that ABORT_DOWNLOAD aborts and cleans up', async () => {
    const sent = [];
    let abortEndpointCalled = false;
    let signalAborted = false;
    let fetchStartedResolve;
    const fetchStarted = new Promise(resolve => { fetchStartedResolve = resolve; });

    const job = {
        job_id: 'job-start-abort-1',
        lease_attempt: 3,
        lease_token: 'tok-3',
        target_url: 'https://portal.example.test/files/large.bin',
        allowed_redirect_hosts: ['portal.example.test'],
        max_bytes: 10 * 1024 * 1024,
        upload: {
            endpoint: 'http://127.0.0.1:45679/v1/jobs/job-start-abort-1',
            bearer_token: 'secret-ingest-tok',
            chunk_bytes: 4 * 1024 * 1024,
        },
    };

    const mockFetch = async (url, opts) => {
        if (String(url).endsWith('/abort')) {
            abortEndpointCalled = true;
            return { status: 204, ok: true };
        }
        return new Promise((_resolve, reject) => {
            opts.signal.addEventListener('abort', () => {
                signalAborted = true;
                const err = new Error('aborted');
                err.name = 'AbortError';
                reject(err);
            }, { once: true });
            fetchStartedResolve();
        });
    };

    const runtimeMessages = [];
    const runtime = {
        async sendMessage(msg) {
            const cloned = structuredClone(msg);
            runtimeMessages.push(cloned);
            const res = handleOffscreenMessage(cloned, {
                fetch: mockFetch,
                sendToBackground: async bgMsg => {
                    sent.push(bgMsg);
                    return { ok: true, abort: false };
                },
                stallTimeoutMs: 5000,
                heartbeatIntervalMs: 5000,
            });
            return { ok: Boolean(res?.ok), runPromise: res?.runPromise };
        },
    };

    let activeRun = null;
    const capturingRuntime = {
        async sendMessage(msg) {
            const out = await runtime.sendMessage(msg);
            if (out.runPromise) activeRun = out.runPromise;
            return { ok: out.ok };
        },
    };

    _setTestState({ resetPort: true, downloadJob: null });
    await startDownloadJob(job, {
        runtime: capturingRuntime,
        skipEnsureOffscreen: true,
        declarativeNetRequest: { async updateSessionRules() {} },
    });

    await fetchStarted;
    assert.equal(runtimeMessages.length, 1);
    assert.deepEqual(runtimeMessages[0], {
        target: 'offscreen',
        type: 'START_DOWNLOAD',
        job,
    });

    await abortActiveDownload({
        runtime: capturingRuntime,
        declarativeNetRequest: { async updateSessionRules() {} },
    });
    assert.ok(activeRun);
    await activeRun;

    assert.equal(signalAborted, true);
    assert.equal(abortEndpointCalled, true);
    assert.equal(runtimeMessages.length, 2);
    assert.deepEqual(runtimeMessages[1], {
        target: 'offscreen',
        type: 'ABORT_DOWNLOAD',
        job_id: 'job-start-abort-1',
    });

    const failed = sent.find(m => m.type === 'DOWNLOAD_FAILED');
    assert.ok(failed);
    assert.equal(failed.job_id, 'job-start-abort-1');
    assert.equal(failed.lease_attempt, 3);

    // Second ABORT_DOWNLOAD finds no lingering controller in activeControllers.
    const secondAbort = handleOffscreenMessage({
        target: 'offscreen',
        type: 'ABORT_DOWNLOAD',
        job_id: 'job-start-abort-1',
    });
    assert.deepEqual(secondAbort, { ok: true, aborted: false });
});
