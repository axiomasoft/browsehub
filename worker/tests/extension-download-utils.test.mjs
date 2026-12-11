import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
    RedirectTracker,
    buildDownloadRefererRule,
    buildRedirectAllowRules,
    buildRedirectBlockRule,
    buildSessionCookiePayload,
    classifyDownloadPrefix,
    evaluateTier2CompletionItem,
    filterProxyBypassList,
    isAllowedRedirectUrl,
    isLoopbackHttpUrl,
    isProxyStatusAllowed,
    isTier2DangerSafe,
    normalizeProgressControlReply,
    parseContentDispositionFilename,
    sanitizeBasename,
    validateContentRange,
    verdictToErrorCode,
} from '../extension/download-utils.mjs';
import { fetchWithValidatedRedirects, runTier1Download } from '../extension/offscreen.js';
import {
    _getTestState,
    _setTestState,
    connect,
    discardIdleTabs,
    handleOffscreenControlMessage,
    handleTier2DownloadChanged,
    setDownloadRefererRule,
} from '../extension/background.js';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const vectorsPath = path.join(__dirname, 'fixtures', 'challenge-vectors.json');

test('ChallengeProfile conformance vectors match Rust ChallengeDetector verdicts', () => {
    const vectors = JSON.parse(fs.readFileSync(vectorsPath, 'utf8'));
    assert.ok(Array.isArray(vectors) && vectors.length >= 10);

    for (const vec of vectors) {
        const bytes = vec.prefix_b64
            ? Uint8Array.from(Buffer.from(vec.prefix_b64, 'base64'))
            : new Uint8Array(0);
        const actual = classifyDownloadPrefix(
            bytes,
            vec.content_type || '',
            vec.profile,
            Boolean(vec.allow_html),
            {
                status: vec.status,
                headers: vec.headers || {},
                cookies: vec.cookies,
            },
        );
        assert.equal(actual, vec.expected_verdict, `vector '${vec.name}' failed`);
    }

    assert.equal(verdictToErrorCode('empty_body'), 'upstream_empty_body');
    assert.equal(verdictToErrorCode('challenge_required'), 'challenge_blocked');
    assert.equal(verdictToErrorCode('upstream_error_page'), 'upstream_error_page');
    assert.equal(verdictToErrorCode('unexpected_html'), 'challenge_or_html_payload');
    assert.equal(verdictToErrorCode('ok'), null);
});

test('discardIdleTabs only discards an eligible inactive tab', async () => {
    const url = 'https://portal.example.test/';
    const discarded = [];
    const tabs = [
        { id: 1, url },
        { id: 2, url, autoDiscardable: false },
        { id: 3, url, active: true },
        { id: 4, url, pinned: true },
        { id: 5, url, audible: true },
        { id: 6, url, discarded: true },
        { id: 7, url, status: 'loading' },
        { id: 8, url: 'chrome://settings/' },
    ];

    const count = await discardIdleTabs({
        force: true,
        tabs: {
            query: async () => tabs,
            discard: async id => { discarded.push(id); },
        },
    });

    assert.equal(count, 1);
    assert.deepEqual(discarded, [1]);
});

test('filterProxyBypassList strips <-loopback> in all forms', () => {
    assert.deepEqual(
        filterProxyBypassList([
            '<-loopback>',
            '  <-LOOPBACK>  ',
            '*.internal,<-loopback>',
            'a.local;<-loopback>',
            '*.corp.local',
            '10.0.0.0/8',
        ]),
        ['*.corp.local', '10.0.0.0/8'],
    );
    assert.deepEqual(filterProxyBypassList(null), []);
});

test('isAllowedRedirectUrl enforces allowlist and HTTPS protocol', () => {
    const allowed = ['portal.example.test', 'files.example.test'];
    const base = 'https://portal.example.test/download/file.html?uid=1';

    assert.equal(isAllowedRedirectUrl('/next?x=1', base, allowed).allowed, true);
    assert.equal(
        isAllowedRedirectUrl('https://files.example.test/file.zip', base, allowed).allowed,
        true,
    );
    assert.equal(
        isAllowedRedirectUrl('https://evil.attacker.example/steal', base, allowed).allowed,
        false,
    );
    assert.equal(
        isAllowedRedirectUrl('http://portal.example.test/downgrade', base, allowed, false).allowed,
        false,
    );
});

test('parseContentDispositionFilename decodes RFC 5987 UTF-8 and blocks traversal', () => {
    assert.equal(
        parseContentDispositionFilename("attachment; filename*=UTF-8''report%2001.zip"),
        'report 01.zip',
    );
    assert.equal(
        parseContentDispositionFilename('attachment; filename="../../etc/passwd"'),
        'passwd',
    );
    assert.equal(parseContentDispositionFilename('attachment; filename=".."'), null);
});

test('validateContentRange checks exact resume offset', () => {
    assert.equal(validateContentRange('bytes 4194304-8388607/10000000', 4194304), true);
    assert.equal(validateContentRange('bytes 0-100/1000', 4194304), false);
    assert.equal(validateContentRange('invalid', 0), false);
});

test('isProxyStatusAllowed is strictly fail-closed', () => {
    assert.equal(isProxyStatusAllowed({ data: { proxy: { status: 'applied' } } }), true);
    assert.equal(isProxyStatusAllowed({ data: { proxy: { status: 'unmanaged' } } }), true);
    assert.equal(isProxyStatusAllowed({ data: { proxy: { status: 'pending_drain' } } }), true);
    assert.equal(isProxyStatusAllowed({ data: { proxy: { status: 'blocked' } } }), false);
    assert.equal(isProxyStatusAllowed({ data: { proxy: { status: 'proxy_auth_failed' } } }), false);
    assert.equal(isProxyStatusAllowed({ data: { proxy: {} } }), false);
    assert.equal(isProxyStatusAllowed({ error: 'disconnected', data: { proxy: { status: 'applied' } } }), false);
    assert.equal(isProxyStatusAllowed(null), false);
});

test('DOWNLOAD_PROGRESS fails closed with abort: true when native-host disconnects', async () => {
    assert.equal(normalizeProgressControlReply({ error: 'Native host closed' }).abort, true);
    assert.equal(normalizeProgressControlReply(null).abort, true);
    assert.equal(normalizeProgressControlReply({ data: { ok: true, abort: false } }).abort, false);

    const res = await handleOffscreenControlMessage(
        { type: 'DOWNLOAD_PROGRESS', job_id: 'job-1', bytes_sent: 1024, chunk_seq: 0 },
        async () => ({ error: 'Native host disconnected' }),
    );
    assert.equal(res.abort, true);
});

test('Tier-1 fetchWithValidatedRedirects and Tier-2 RedirectTracker enforce identical allowlist', async () => {
    const allowed = ['portal.example.test', 'files.example.test'];
    const baseUrl = 'https://portal.example.test/download/file.html?uid=1';

    const okRes = await fetchWithValidatedRedirects(
        baseUrl,
        allowed,
        new AbortController().signal,
        {},
        async (_url, opts) => {
            assert.equal(opts.redirect, 'follow');
            return {
                status: 200,
                type: 'basic',
                redirected: true,
                url: 'https://files.example.test/docs/contract.pdf',
            };
        },
    );
    assert.equal(okRes.finalUrl, 'https://files.example.test/docs/contract.pdf');

    await assert.rejects(
        () => fetchWithValidatedRedirects(
            baseUrl,
            allowed,
            new AbortController().signal,
            {},
            async () => ({
                status: 200,
                type: 'basic',
                redirected: true,
                url: 'https://evil.attacker.example/steal',
                body: { cancel: async () => {} },
            }),
        ),
        err => err.errorCode === 'redirect_disallowed',
    );

    const tracker = new RedirectTracker(allowed, false, 3);
    assert.equal(tracker.recordRedirect('r1', baseUrl, 'https://files.example.test/hop1').allowed, true);
    assert.equal(tracker.recordRedirect('r1', 'https://files.example.test/hop1', 'https://portal.example.test/hop2').allowed, true);
    assert.equal(tracker.recordRedirect('r1', 'https://portal.example.test/hop2', 'https://files.example.test/hop3').allowed, true);
    assert.equal(tracker.recordRedirect('r1', 'https://files.example.test/hop3', 'https://portal.example.test/hop4').allowed, false);
    assert.equal(tracker.recordRedirect('r2', baseUrl, 'https://evil.attacker.example/steal').allowed, false);

    assert.equal(
        evaluateTier2CompletionItem(
            { danger: 'safe', finalUrl: 'https://evil.attacker.example/steal' },
            { target_url: baseUrl, allowed_redirect_hosts: allowed },
        ).errorCode,
        'redirect_disallowed',
    );
});

test('Protect check strictly requires danger === safe', async () => {
    assert.equal(isTier2DangerSafe('safe'), true);
    assert.equal(isTier2DangerSafe('accepted'), false);
    assert.equal(isTier2DangerSafe('file'), false);

    for (const dangerState of ['accepted', 'file']) {
        const failedEvents = [];
        let cancelledId = null;
        let erasedId = null;
        _setTestState({
            downloadJob: {
                job: {
                    job_id: 'job-protect-1',
                    target_url: 'https://portal.example.test/doc.pdf',
                    allowed_redirect_hosts: ['portal.example.test'],
                    expected_filename: 'doc.pdf',
                },
                mode: 'downloads_api',
                challengeRetried: false,
                tier2DownloadId: 77,
                relativeFilename: 'browsehub-jobs/job-protect-1.bin',
            },
        });
        const handled = await handleTier2DownloadChanged(
            { id: 77, danger: { current: dangerState } },
            {
                request: async msg => {
                    failedEvents.push(msg);
                    return { data: { ok: true } };
                },
                downloads: {
                    cancel: async id => { cancelledId = id; },
                    erase: async ({ id }) => { erasedId = id; },
                    removeFile: async () => {},
                    search: async () => [],
                },
            },
        );
        assert.equal(handled, true);
        assert.equal(cancelledId, 77);
        assert.equal(erasedId, 77);
        assert.equal(failedEvents[0].method, 'download_failed');
        assert.equal(failedEvents[0].error_code, 'protect_quarantined');
    }
});

test('Tier-2 complete only deletes browser file and history after explicit cleanup_download_id ACK', async () => {
    const job = {
        job_id: '0194b8c0-7f2a-7d10-9a11-4f8c2a1b3e77',
        target_url: 'https://portal.example.test/doc.pdf',
        allowed_redirect_hosts: ['portal.example.test'],
        expected_filename: null,
    };

    let removed = [];
    let erased = [];
    let sentPayloads = [];
    _setTestState({
        downloadJob: {
            job,
            mode: 'downloads_api',
            challengeRetried: false,
            tier2DownloadId: 88,
            relativeFilename: `browsehub-jobs/${job.job_id}.bin`,
        },
    });
    await handleTier2DownloadChanged(
        { id: 88, state: { current: 'complete' } },
        {
            request: async msg => {
                sentPayloads.push(msg);
                return { error: 'timeout' };
            },
            downloads: {
                cancel: async () => {},
                removeFile: async id => { removed.push(id); },
                erase: async ({ id }) => { erased.push(id); },
                search: async () => [{
                    id: 88,
                    danger: 'safe',
                    finalUrl: 'https://portal.example.test/doc.pdf',
                    filename: `/home/operator/.local/state/browsehub/downloads/browsehub-jobs/${job.job_id}.bin`,
                    mime: 'application/pdf',
                    fileSize: 1234,
                }],
            },
        },
    );
    assert.equal(sentPayloads[0].method, 'download_tier2_complete');
    assert.equal(sentPayloads[0].filename, null);
    assert.deepEqual(removed, []);
    assert.deepEqual(erased, []);

    removed = [];
    erased = [];
    sentPayloads = [];
    _setTestState({
        downloadJob: {
            job: { ...job, expected_filename: '/tmp/local/report_01.zip' },
            mode: 'downloads_api',
            challengeRetried: false,
            tier2DownloadId: 99,
            relativeFilename: `browsehub-jobs/${job.job_id}.bin`,
        },
    });
    await handleTier2DownloadChanged(
        { id: 99, state: { current: 'complete' } },
        {
            request: async msg => {
                sentPayloads.push(msg);
                return { data: { ok: true, cleanup_download_id: 99 } };
            },
            downloads: {
                cancel: async () => {},
                removeFile: async id => { removed.push(id); },
                erase: async ({ id }) => { erased.push(id); },
                search: async () => [{
                    id: 99,
                    danger: 'safe',
                    finalUrl: 'https://portal.example.test/doc.pdf',
                    filename: `/home/operator/downloads/browsehub-jobs/${job.job_id}.bin`,
                    mime: 'application/zip',
                    fileSize: 4096,
                }],
            },
        },
    );
    assert.equal(sentPayloads[0].filename, 'report_01.zip');
    assert.deepEqual(removed, [99]);
    assert.deepEqual(erased, [99]);
});

test('DNR rules use urlFilter within Chrome 2KB RE2 limit', async () => {
    const longParams = Array.from({ length: 120 }, (_, i) => `param${i}=value_${i}`).join('&');
    const longUrl = `https://portal.example.test/export/download.html?${longParams}`;
    assert.ok(longUrl.length > 1000);

    const refRule = buildDownloadRefererRule(910001, longUrl, 'https://portal.example.test/', ['xmlhttprequest', 'other']);
    assert.ok(refRule);
    assert.equal(refRule.condition.urlFilter, `|${longUrl}|`);
    assert.equal('regexFilter' in refRule.condition, false);

    let capturedUpdate = null;
    const ok = await setDownloadRefererRule(longUrl, 'https://portal.example.test/', ['xmlhttprequest', 'other'], ['portal.example.test', 'files.example.test'], {
        async updateSessionRules(arg) {
            capturedUpdate = arg;
        },
    });
    assert.equal(ok, true);
    const blRule = capturedUpdate.addRules.find(r => r.action.type === 'block');
    assert.ok(blRule);
    assert.ok(buildRedirectAllowRules(910010, longUrl, ['portal.example.test'], ['xmlhttprequest']).length >= 4);
    assert.ok(buildRedirectBlockRule(910002, ['portal.example.test'], ['xmlhttprequest'], longUrl));
    assert.equal(isLoopbackHttpUrl('http://127.0.0.1:8080/a'), true);
    assert.equal(isLoopbackHttpUrl('http://127.0.0.1.evil.com/a'), false);
});

test('Tier-1 stalled stream triggers no-progress stall AbortController and recommends Tier-2 fallback', async () => {
    const sent = [];
    let abortFetchCalled = false;
    let signalAborted = false;

    const stalledJob = {
        job_id: 'job-stall-1',
        target_url: 'https://portal.example.test/download/file.pdf?uid=9',
        allowed_redirect_hosts: ['portal.example.test'],
        max_bytes: 10 * 1024 * 1024,
        upload: {
            endpoint: 'http://127.0.0.1:45678/v1/jobs/job-stall-1',
            bearer_token: 'tok',
            chunk_bytes: 4 * 1024 * 1024,
        },
    };

    const mockFetch = async (url, opts) => {
        if (String(url).endsWith('/abort')) {
            abortFetchCalled = true;
            return { status: 204, ok: true };
        }
        opts.signal.addEventListener('abort', () => {
            signalAborted = true;
        });
        return {
            status: 200,
            type: 'basic',
            redirected: false,
            url: stalledJob.target_url,
            headers: new Headers({
                'content-type': 'application/pdf',
                'content-length': '1048576',
            }),
            body: {
                getReader() {
                    return {
                        read() {
                            return new Promise(() => {});
                        },
                        async cancel() {},
                    };
                },
            },
        };
    };

    await runTier1Download(stalledJob, {
        fetch: mockFetch,
        sendToBackground: async msg => {
            sent.push(msg);
            return { ok: true, abort: false };
        },
        stallTimeoutMs: 40,
        heartbeatIntervalMs: 5000,
    });

    assert.equal(signalAborted, true);
    assert.equal(abortFetchCalled, true);
    const failed = sent.find(m => m.type === 'DOWNLOAD_FAILED');
    assert.ok(failed);
    assert.equal(failed.error_code, 'browser_timeout');
    assert.equal(failed.fallback_to_downloads_recommended, true);
});

test('buildSessionCookiePayload filters by configured session_cookie_prefixes', () => {
    const cookies = [
        { name: 'challenge-auth-1', value: 'tok123', expirationDate: 1900000000 },
        { name: 'session', value: 'abc' },
    ];
    const payload = buildSessionCookiePayload(cookies, 'portal.example.test', 'UA/1.0', ['challenge-auth']);
    assert.ok(payload);
    assert.equal(payload.domain, 'portal.example.test');
    assert.equal(payload.expires_at, 1900000000);
    assert.equal(payload.session_auth_present, true);

    assert.equal(
        buildSessionCookiePayload([{ name: 'other', value: '1' }], 'portal.example.test', null, ['challenge-auth']),
        null,
    );
});

test('native-host onDisconnect immediately aborts active Tier-1 transfer', async () => {
    let disconnectCb = null;
    const runtime = {
        lastError: null,
        sentMessages: [],
        connectNative() {
            return {
                onMessage: { addListener: () => {} },
                onDisconnect: { addListener: fn => { disconnectCb = fn; } },
                postMessage: () => {},
            };
        },
        async sendMessage(msg) {
            runtime.sentMessages.push(msg);
            return { ok: true };
        },
    };
    _setTestState({ resetPort: true, downloadJob: null });
    connect({ runtime, skipReconnect: true });
    _setTestState({
        downloadJob: {
            job: { job_id: 'job-t1-disc', lease_attempt: 1, lease_token: 't1', upload: { bearer_token: 'sec' } },
            mode: 'mv3_loopback',
            challengeRetried: false,
            tier2DownloadId: null,
            tier2Completed: false,
            aborted: false,
            relativeFilename: 'browsehub-jobs/job-t1-disc.bin',
        },
    });
    disconnectCb?.();
    await new Promise(r => setTimeout(r, 10));
    assert.equal(_getTestState().activeDownloadJob, null);
    assert.deepEqual(runtime.sentMessages, [
        { target: 'offscreen', type: 'ABORT_DOWNLOAD', job_id: 'job-t1-disc' },
    ]);
});
