import {
    RedirectTracker,
    buildDownloadRefererRule,
    buildRedirectAllowRules,
    buildRedirectBlockRule,
    buildSessionCookiePayload,
    classifyDownloadPrefix,
    evaluateTier2CompletionItem,
    filterProxyBypassList,
    isLoopbackHttpUrl,
    isProxyStatusAllowed,
    isTier2DangerSafe,
    normalizeProgressControlReply,
    sanitizeBasename,
} from './download-utils.mjs';

const BUILD_NATIVE_HOST_NAME = '__BROWSEHUB_NATIVE_HOST__';
const NATIVE_HOST_NAME = BUILD_NATIVE_HOST_NAME.startsWith('__')
    ? 'org.axiomasoft.browsehub'
    : BUILD_NATIVE_HOST_NAME;

let port;
const pending = new Map();

// In-memory only: proxy & download bearer tokens never touch chrome.storage, disk, or logs.
let activeProxy = null;
let appliedGeneration = null;
let transientBlocked = false;
let proxyApplyChain = Promise.resolve();
let heartbeatInFlight = null;
let syncTimer = null;
let reconnectTimer = null;
let reconnectDelayMs = 500;
let activeCookieSyncDomains = [];
let activeSessionCookiePrefixes = [];
const lastExportedCookieFingerprints = new Map();
const authAttempts = new Map();

// Active download job (max 1 concurrent download per browser profile)
const DNR_REFERER_RULE_ID = 910001;
const DNR_REDIRECT_BLOCK_RULE_ID = 910002;
const DNR_REDIRECT_ALLOW_BASE_RULE_ID = 910010;
const DNR_REDIRECT_ALLOW_MAX_RULES = 90;
let activeRedirectAllowRuleIds = [];
let activeDownloadJob = null;
let activeRedirectTracker = null;
let tier2HeartbeatTimer = null;

const activeChallengeTabIds = new Set();

const IDLE_TAB_DISCARD_INTERVAL_MS = 60_000;
const IDLE_DISCARD_EXCLUDED_URL_PREFIXES = [
    'chrome://',
    'browser://',
    'about:blank',
    'chrome-extension://',
    'devtools://',
    'chrome-error://',
];
let lastIdleDiscardAt = null;

function failAllPending(error) {
    for (const [id, resolve] of pending) {
        pending.delete(id);
        resolve({ error });
    }
}

function scheduleReconnect() {
    if (reconnectTimer) return;
    const delay = reconnectDelayMs;
    reconnectDelayMs = Math.min(reconnectDelayMs * 2, 15000);
    reconnectTimer = setTimeout(() => {
        reconnectTimer = null;
        heartbeat();
    }, delay);
}

function statusRequestPayload() {
    return {
        method: 'status',
        applied_generation: appliedGeneration,
        extension_version: (typeof chrome !== 'undefined' && chrome.runtime?.getManifest?.()?.version) || null,
    };
}

export function connect(deps = {}) {
    if (port) return port;
    const runtimeApi = deps.runtime || (typeof chrome !== 'undefined' ? chrome.runtime : undefined);
    const channel = runtimeApi.connectNative(NATIVE_HOST_NAME);
    port = channel;
    channel.onMessage.addListener(reply => {
        reconnectDelayMs = 500;
        pending.get(reply.id)?.(reply);
    });
    channel.onDisconnect.addListener(() => {
        const chromeLastError = typeof chrome !== 'undefined' ? chrome?.runtime?.lastError?.message : undefined;
        const error = runtimeApi?.lastError?.message || chromeLastError || 'Native host connection closed';
        port = undefined;
        failAllPending(error);
        abortActiveDownload(deps).catch(() => {});
        if (!deps.skipReconnect) {
            scheduleReconnect();
        }
    });
    return channel;
}

function request(message, timeoutMs = 15000) {
    const id = crypto.randomUUID();
    return new Promise(resolve => {
        const finish = reply => {
            clearTimeout(timer);
            pending.delete(id);
            resolve(reply);
        };
        const timer = setTimeout(() => {
            const stalePort = port;
            port = undefined;
            if (stalePort) {
                try { stalePort.disconnect(); } catch {}
            }
            finish({ error: `Native host did not respond within ${Math.round(timeoutMs / 1000)}s` });
            failAllPending('Reconnecting native host after timeout');
            scheduleReconnect();
        }, timeoutMs);
        pending.set(id, finish);
        try {
            connect().postMessage({ ...message, id });
        } catch (error) {
            finish({ error: error.message });
            scheduleReconnect();
        }
    });
}

function setProxySettings(config) {
    return new Promise((resolve, reject) => {
        chrome.proxy.settings.set({ value: config, scope: 'regular' }, () => {
            if (chrome.runtime.lastError) reject(new Error(chrome.runtime.lastError.message));
            else resolve();
        });
    });
}

function getProxySettings() {
    return new Promise((resolve, reject) => {
        chrome.proxy.settings.get({ incognito: false }, details => {
            if (chrome.runtime.lastError) reject(new Error(chrome.runtime.lastError.message));
            else resolve(details);
        });
    });
}

function applyDesiredProxy(desired) {
    const run = async () => {
        if (!desired || !desired.generation) return;
        if (Array.isArray(desired.cookie_sync_domains)) {
            activeCookieSyncDomains = desired.cookie_sync_domains
                .filter(d => typeof d === 'string' && d.trim() !== '')
                .map(d => d.trim().toLowerCase());
        }
        if (Array.isArray(desired.session_cookie_prefixes)) {
            activeSessionCookiePrefixes = desired.session_cookie_prefixes
                .filter(p => typeof p === 'string' && p.trim() !== '')
                .map(p => p.trim().toLowerCase());
        }
        if (desired.pending_drain) return;

        const isTransient = desired.mode === 'blocked'
            && (desired.block_reason === 'sync_agent_unavailable'
                || String(desired.generation).startsWith('transient:'));

        if (!isTransient && appliedGeneration === desired.generation && !desired.force_reapply) {
            return;
        }
        if (isTransient && transientBlocked && !desired.force_reapply) {
            return;
        }

        try {
            if (desired.mode === 'blocked') {
                activeProxy = null;
                authAttempts.clear();
                await setProxySettings({
                    mode: 'fixed_servers',
                    rules: {
                        singleProxy: { scheme: 'http', host: '127.0.0.1', port: 1 },
                        bypassList: ['<-loopback>'],
                    },
                });
                const check = await getProxySettings();
                if (check.levelOfControl !== 'controlled_by_this_extension') {
                    await request({
                        method: 'proxy_ack',
                        generation: desired.generation,
                        status: 'policy_conflict',
                        error: `Proxy levelOfControl=${check.levelOfControl}`,
                    });
                    return;
                }
                if (isTransient) {
                    transientBlocked = true;
                } else {
                    transientBlocked = false;
                    appliedGeneration = desired.generation;
                    await request({
                        method: 'proxy_ack',
                        generation: desired.generation,
                        status: desired.force_revoke ? 'revoked' : 'blocked',
                    });
                }
                return;
            }

            if (desired.mode === 'direct') {
                activeProxy = null;
                transientBlocked = false;
                authAttempts.clear();
                await setProxySettings({ mode: 'direct' });
                const check = await getProxySettings();
                if (check.levelOfControl !== 'controlled_by_this_extension') {
                    await request({
                        method: 'proxy_ack',
                        generation: desired.generation,
                        status: 'policy_conflict',
                        error: `Proxy levelOfControl=${check.levelOfControl}`,
                    });
                    return;
                }
                appliedGeneration = desired.generation;
                await request({
                    method: 'proxy_ack',
                    generation: desired.generation,
                    status: 'applied',
                });
                return;
            }

            if (desired.mode === 'proxy' && desired.proxy) {
                const { scheme, host, port: proxyPort } = desired.proxy;
                if (!scheme || !host || !proxyPort) {
                    throw new Error('Incomplete proxy descriptor');
                }
                activeProxy = null;
                transientBlocked = false;
                authAttempts.clear();
                const safeBypass = filterProxyBypassList(desired.bypassList);
                await setProxySettings({
                    mode: 'fixed_servers',
                    rules: {
                        singleProxy: {
                            scheme,
                            host,
                            port: Number(proxyPort),
                        },
                        bypassList: safeBypass,
                    },
                });
                const check = await getProxySettings();
                if (check.levelOfControl !== 'controlled_by_this_extension') {
                    await request({
                        method: 'proxy_ack',
                        generation: desired.generation,
                        status: 'policy_conflict',
                        error: `Proxy levelOfControl=${check.levelOfControl}`,
                    });
                    return;
                }
                appliedGeneration = desired.generation;
                await request({
                    method: 'proxy_ack',
                    generation: desired.generation,
                    status: 'applied',
                });
            }
        } catch (error) {
            await request({
                method: 'proxy_ack',
                generation: desired.generation,
                status: 'error',
                error: String(error?.message || error).slice(0, 300),
            }).catch(() => {});
        }
    };

    proxyApplyChain = proxyApplyChain.then(run, run);
    return proxyApplyChain;
}

if (typeof chrome !== 'undefined' && chrome.webRequest?.onAuthRequired) {
    chrome.webRequest.onAuthRequired.addListener(
        details => {
            if (!details.isProxy) return {};
            const key = `${details.requestId}:${details.challenger?.host || ''}:${details.challenger?.port || ''}`;
            const count = (authAttempts.get(key) || 0) + 1;
            authAttempts.set(key, count);
            if (authAttempts.size > 128) {
                const oldest = authAttempts.keys().next().value;
                if (oldest !== undefined) authAttempts.delete(oldest);
            }
            if (!activeProxy || !activeProxy.username || !activeProxy.password || count > 2) {
                return { cancel: true };
            }
            return {
                authCredentials: {
                    username: activeProxy.username,
                    password: activeProxy.password,
                },
            };
        },
        { urls: ['<all_urls>'] },
        ['blocking'],
    );
}

export async function setDownloadRefererRule(targetUrl, refererUrl, resourceTypes, allowedHosts = [], dnrApi = null) {
    const api = dnrApi || (typeof chrome !== 'undefined' ? chrome.declarativeNetRequest : undefined);
    if (!api?.updateSessionRules) return false;

    const removeRuleIds = [DNR_REFERER_RULE_ID, DNR_REDIRECT_BLOCK_RULE_ID, ...activeRedirectAllowRuleIds];
    const addRules = [];
    const allowHttp = isLoopbackHttpUrl(targetUrl);

    const refererRule = buildDownloadRefererRule(DNR_REFERER_RULE_ID, targetUrl, refererUrl, resourceTypes);
    if (refererRule) addRules.push(refererRule);

    const allowRules = buildRedirectAllowRules(
        DNR_REDIRECT_ALLOW_BASE_RULE_ID,
        targetUrl,
        allowedHosts,
        resourceTypes,
        allowHttp,
    ).slice(0, DNR_REDIRECT_ALLOW_MAX_RULES);
    activeRedirectAllowRuleIds = allowRules.map(r => r.id);
    if (allowRules.length > 0) {
        addRules.push(...allowRules);
        const blockRule = buildRedirectBlockRule(DNR_REDIRECT_BLOCK_RULE_ID, allowedHosts, resourceTypes, targetUrl);
        if (blockRule) addRules.push(blockRule);
    }

    await api.updateSessionRules({ removeRuleIds, addRules });
    return true;
}

async function clearDownloadRefererRule(dnrApi = null) {
    const api = dnrApi || (typeof chrome !== 'undefined' ? chrome.declarativeNetRequest : undefined);
    if (!api?.updateSessionRules) return;
    const removeRuleIds = [DNR_REFERER_RULE_ID, DNR_REDIRECT_BLOCK_RULE_ID, ...activeRedirectAllowRuleIds];
    activeRedirectAllowRuleIds = [];
    await api.updateSessionRules({ removeRuleIds, addRules: [] }).catch(() => {});
}

async function ensureOffscreenDocument() {
    if (typeof chrome === 'undefined' || !chrome.offscreen?.createDocument) return;
    const existing = await chrome.offscreen.hasDocument?.().catch(() => false);
    if (existing) return;
    await chrome.offscreen.createDocument({
        url: 'offscreen.html',
        reasons: ['BLOBS'],
        justification: 'Stream downloaded task artifact into local BrowseHub ingest server',
    }).catch(err => {
        if (!String(err?.message || err).includes('Only a single offscreen')) {
            throw err;
        }
    });
}

async function closeOffscreenDocumentIfIdle(offscreenApi = null) {
    const api = offscreenApi || (typeof chrome !== 'undefined' ? chrome.offscreen : undefined);
    if (!api?.closeDocument || activeDownloadJob) return;
    const hasDoc = await api.hasDocument?.().catch(() => false);
    if (hasDoc) {
        await api.closeDocument().catch(() => {});
    }
}

function stopTier2Heartbeat() {
    if (tier2HeartbeatTimer !== null) {
        clearInterval(tier2HeartbeatTimer);
        tier2HeartbeatTimer = null;
    }
}

async function cleanupActiveDownload(deps = {}) {
    stopTier2Heartbeat();
    await clearDownloadRefererRule(deps.declarativeNetRequest);
    activeRedirectTracker?.reset();
    activeRedirectTracker = null;
    if (activeDownloadJob?.job?.upload && typeof activeDownloadJob.job.upload === 'object') {
        activeDownloadJob.job.upload.bearer_token = '';
    }
    activeDownloadJob = null;
    await closeOffscreenDocumentIfIdle(deps.offscreen);
}

export async function abortActiveDownload(deps = {}) {
    const current = activeDownloadJob;
    if (!current) {
        stopTier2Heartbeat();
        return;
    }
    current.aborted = true;
    const runtimeApi = deps.runtime || (typeof chrome !== 'undefined' ? chrome.runtime : undefined);
    const downloadsApi = deps.downloads || (typeof chrome !== 'undefined' ? chrome.downloads : undefined);
    const jobId = current.job.job_id;
    const mode = current.mode;
    const tier2Id = current.tier2DownloadId;
    const tier2Completed = Boolean(current.tier2Completed);
    await cleanupActiveDownload(deps);

    if (mode === 'mv3_loopback' && runtimeApi?.sendMessage) {
        await runtimeApi.sendMessage({
            target: 'offscreen',
            type: 'ABORT_DOWNLOAD',
            job_id: jobId,
        }).catch(() => {});
    } else if (mode === 'downloads_api' && tier2Id != null && !tier2Completed && downloadsApi) {
        await downloadsApi.cancel?.(tier2Id).catch(() => {});
        await downloadsApi.erase?.({ id: tier2Id }).catch(() => {});
    }
}

async function waitForChallengeResolution(job) {
    const challengeUrl = job.referer_url || job.target_url;
    const tab = await chrome.tabs.create({ url: challengeUrl, active: true }).catch(() => null);
    if (!tab?.id) return false;
    const tabId = tab.id;
    activeChallengeTabIds.add(tabId);
    const deadline = Date.now() + 45000;
    const profile = job.challenge_profile || null;
    try {
        while (Date.now() < deadline) {
            await new Promise(resolve => setTimeout(resolve, 1500));
            const current = await chrome.tabs.get(tabId).catch(() => null);
            if (!current) return false;
            if (current.status === 'complete' && typeof current.url === 'string' && current.url.startsWith('https://')) {
                const [snap] = await chrome.scripting.executeScript({
                    target: { tabId },
                    // Runs in the target tab's DOM context, not the service worker.
                    // eslint-disable-next-line no-undef
                    func: () => (document.documentElement?.innerHTML || '').slice(0, 8192),
                }).catch(() => [{ result: '' }]);
                const html = snap?.result || '';
                if (!html) continue;
                const bytes = new TextEncoder().encode(html);
                const verdict = classifyDownloadPrefix(bytes, 'text/html', profile, true);
                if (verdict === 'ok') {
                    return true;
                }
            }
        }
        return false;
    } finally {
        activeChallengeTabIds.delete(tabId);
        await chrome.tabs.remove(tabId).catch(() => {});
    }
}

async function abortActiveDownloadOnRedirect(reason, deps = {}) {
    const current = activeDownloadJob;
    if (!current) return;
    const jobId = current.job.job_id;
    const leaseAttempt = current.job.lease_attempt ?? null;
    const leaseToken = current.job.lease_token ?? null;
    const requestFn = deps.request || request;
    await abortActiveDownload(deps);
    await requestFn({
        method: 'download_failed',
        job_id: jobId,
        lease_attempt: leaseAttempt,
        lease_token: leaseToken,
        error_code: 'redirect_disallowed',
        detail: String(reason || 'Redirect outside allowlist or max hops exceeded').slice(0, 300),
        http_status: null,
        retryable: false,
        fallback_to_downloads_recommended: false,
    }).catch(() => {});
}

if (typeof chrome !== 'undefined' && chrome.webRequest?.onBeforeRedirect) {
    chrome.webRequest.onBeforeRedirect.addListener(
        details => {
            if (!activeDownloadJob || activeDownloadJob.aborted || !activeRedirectTracker || details.tabId !== -1) return;
            const ingestEndpoint = activeDownloadJob.job?.upload?.endpoint;
            if (ingestEndpoint && typeof details.url === 'string' && details.url.startsWith(ingestEndpoint)) {
                return;
            }
            const verdict = activeRedirectTracker.recordRedirect(
                details.requestId,
                details.url,
                details.redirectUrl,
            );
            if (!verdict.allowed) {
                activeDownloadJob.aborted = true;
                activeDownloadJob.redirectError = verdict.reason;
                abortActiveDownloadOnRedirect(verdict.reason).catch(() => {});
            }
        },
        { urls: ['<all_urls>'] },
    );
}

export async function startDownloadJob(job, deps = {}) {
    if (!job || !job.job_id || !job.target_url) return;
    if (activeDownloadJob) return;

    const runtimeApi = deps.runtime || (typeof chrome !== 'undefined' ? chrome.runtime : undefined);
    const downloadsApi = deps.downloads || (typeof chrome !== 'undefined' ? chrome.downloads : undefined);
    const requestFn = deps.request || request;
    const mode = job.mode === 'downloads_api' ? 'downloads_api' : 'mv3_loopback';
    const allowHttp = isLoopbackHttpUrl(job.target_url);
    activeRedirectTracker = new RedirectTracker(job.allowed_redirect_hosts, allowHttp);
    const jobEntry = {
        job,
        mode,
        challengeRetried: false,
        tier2DownloadId: null,
        tier2Completed: false,
        aborted: false,
        redirectError: null,
        relativeFilename: job.relative_filename || `browsehub-jobs/${job.job_id}.bin`,
    };
    activeDownloadJob = jobEntry;

    try {
        if (mode === 'mv3_loopback') {
            await setDownloadRefererRule(
                job.target_url,
                job.referer_url,
                ['xmlhttprequest', 'other'],
                job.allowed_redirect_hosts,
                deps.declarativeNetRequest,
            );
            if (jobEntry.aborted || activeDownloadJob !== jobEntry) return;
            if (!deps.skipEnsureOffscreen) {
                await ensureOffscreenDocument();
            }
            if (jobEntry.aborted || activeDownloadJob !== jobEntry) return;
            try {
                await runtimeApi.sendMessage({
                    target: 'offscreen',
                    type: 'START_DOWNLOAD',
                    job,
                });
            } catch {
                if (jobEntry.aborted || activeDownloadJob !== jobEntry) return;
                await new Promise(resolve => setTimeout(resolve, 100));
                if (jobEntry.aborted || activeDownloadJob !== jobEntry) return;
                await runtimeApi.sendMessage({
                    target: 'offscreen',
                    type: 'START_DOWNLOAD',
                    job,
                });
            }
            if (jobEntry.aborted || activeDownloadJob !== jobEntry) {
                await runtimeApi?.sendMessage?.({
                    target: 'offscreen',
                    type: 'ABORT_DOWNLOAD',
                    job_id: job.job_id,
                }).catch(() => {});
            }
            return;
        }

        if (!downloadsApi?.download) {
            throw new Error('chrome.downloads API unavailable');
        }
        await setDownloadRefererRule(
            job.target_url,
            job.referer_url,
            ['main_frame', 'sub_frame', 'other'],
            job.allowed_redirect_hosts,
            deps.declarativeNetRequest,
        );
        if (jobEntry.aborted || activeDownloadJob !== jobEntry) return;
        const downloadId = await downloadsApi.download({
            url: job.target_url,
            filename: jobEntry.relativeFilename,
            conflictAction: 'overwrite',
            saveAs: false,
        });
        if (jobEntry.aborted || !activeDownloadJob || activeDownloadJob !== jobEntry) {
            await downloadsApi.cancel?.(downloadId).catch(() => {});
            await downloadsApi.erase?.({ id: downloadId }).catch(() => {});
            return;
        }
        jobEntry.tier2DownloadId = downloadId;

        stopTier2Heartbeat();
        tier2HeartbeatTimer = setInterval(async () => {
            if (!activeDownloadJob || activeDownloadJob !== jobEntry || jobEntry.tier2DownloadId !== downloadId) return;
            const [item] = await downloadsApi.search({ id: downloadId }).catch(() => []);
            const reply = await requestFn({
                method: 'download_progress',
                job_id: job.job_id,
                lease_attempt: job.lease_attempt ?? null,
                lease_token: job.lease_token ?? null,
                bytes_sent: item?.bytesReceived || 0,
                chunk_seq: 0,
            });
            const verdict = normalizeProgressControlReply(reply);
            if (verdict.abort) {
                await abortActiveDownload(deps);
            }
        }, 9000);
    } catch (error) {
        const failedJobId = job.job_id;
        const wasAborted = jobEntry.aborted;
        await cleanupActiveDownload(deps);
        if (!wasAborted) {
            await requestFn({
                method: 'download_failed',
                job_id: failedJobId,
                lease_attempt: job.lease_attempt ?? null,
                lease_token: job.lease_token ?? null,
                error_code: 'source_unavailable',
                detail: String(error?.message || error).slice(0, 300),
                http_status: null,
                retryable: true,
                fallback_to_downloads_recommended: mode === 'mv3_loopback',
            }).catch(() => {});
        }
    }
}

if (typeof chrome !== 'undefined' && chrome.downloads?.onDeterminingFilename) {
    chrome.downloads.onDeterminingFilename.addListener((item, suggest) => {
        if (
            activeDownloadJob
            && activeDownloadJob.mode === 'downloads_api'
            && (activeDownloadJob.tier2DownloadId === item.id
                || item.byExtensionId === chrome.runtime.id)
        ) {
            suggest({
                filename: activeDownloadJob.relativeFilename,
                conflictAction: 'overwrite',
            });
            return true;
        }
        return false;
    });
}

export async function handleTier2DownloadChanged(delta, deps = {}) {
    if (!activeDownloadJob || activeDownloadJob.mode !== 'downloads_api' || activeDownloadJob.aborted) return false;
    if (delta.id !== activeDownloadJob.tier2DownloadId) return false;

    const requestFn = deps.request || request;
    const downloadsApi = deps.downloads || (typeof chrome !== 'undefined' ? chrome.downloads : undefined);
    const currentJob = activeDownloadJob;
    const jobId = currentJob.job.job_id;
    const leaseAttempt = currentJob.job.lease_attempt ?? null;
    const leaseToken = currentJob.job.lease_token ?? null;

    if (delta.danger?.current && !isTier2DangerSafe(delta.danger.current)) {
        await downloadsApi.cancel(delta.id).catch(() => {});
        await downloadsApi.erase({ id: delta.id }).catch(() => {});
        await requestFn({
            method: 'download_failed',
            job_id: jobId,
            lease_attempt: leaseAttempt,
            lease_token: leaseToken,
            error_code: 'protect_quarantined',
            detail: 'Browser Protect danger=' + delta.danger.current,
            http_status: null,
            retryable: false,
            fallback_to_downloads_recommended: false,
        });
        await cleanupActiveDownload(deps);
        return true;
    }

    if (delta.state?.current === 'interrupted') {
        await downloadsApi.erase({ id: delta.id }).catch(() => {});
        await requestFn({
            method: 'download_failed',
            job_id: jobId,
            lease_attempt: leaseAttempt,
            lease_token: leaseToken,
            error_code: 'source_unavailable',
            detail: delta.error?.current || 'Tier-2 browser download interrupted',
            http_status: null,
            retryable: true,
            fallback_to_downloads_recommended: false,
        });
        await cleanupActiveDownload(deps);
        return true;
    }

    if (delta.state?.current === 'complete') {
        currentJob.tier2Completed = true;
        stopTier2Heartbeat();
        let items;
        try {
            items = await downloadsApi.search({ id: delta.id });
        } catch {
            await requestFn({
                method: 'download_failed',
                job_id: jobId,
                lease_attempt: leaseAttempt,
                lease_token: leaseToken,
                error_code: 'source_unavailable',
                detail: 'downloads.search failed on completion',
                http_status: null,
                retryable: true,
                fallback_to_downloads_recommended: false,
            }).catch(() => {});
            await cleanupActiveDownload(deps);
            return true;
        }

        const item = Array.isArray(items) ? items[0] : null;
        const allowHttp = isLoopbackHttpUrl(currentJob.job.target_url);
        const evalResult = evaluateTier2CompletionItem(item, currentJob.job, allowHttp);
        if (!evalResult.ok) {
            await downloadsApi.removeFile(delta.id).catch(() => {});
            await downloadsApi.erase({ id: delta.id }).catch(() => {});
            await requestFn({
                method: 'download_failed',
                job_id: jobId,
                lease_attempt: leaseAttempt,
                lease_token: leaseToken,
                error_code: evalResult.errorCode,
                detail: evalResult.detail,
                http_status: null,
                retryable: evalResult.retryable,
                fallback_to_downloads_recommended: false,
            });
            await cleanupActiveDownload(deps);
            return true;
        }

        const safeName = sanitizeBasename(currentJob.job.expected_filename, jobId)
            || sanitizeBasename(item.filename, jobId);

        const ack = await requestFn({
            method: 'download_tier2_complete',
            job_id: jobId,
            lease_attempt: leaseAttempt,
            lease_token: leaseToken,
            download_id: delta.id,
            relative_path: currentJob.relativeFilename,
            filename: safeName,
            mime: item.mime || null,
            bytes: item.fileSize || null,
        }).catch(() => ({ error: 'native_request_failed' }));

        if (ack && !ack.error && ack.data?.cleanup_download_id === delta.id) {
            await downloadsApi.removeFile(delta.id).catch(() => {});
            await downloadsApi.erase({ id: delta.id }).catch(() => {});
        }
        await cleanupActiveDownload(deps);
        return true;
    }

    return false;
}

if (typeof chrome !== 'undefined' && chrome.downloads?.onChanged) {
    chrome.downloads.onChanged.addListener(delta => {
        handleTier2DownloadChanged(delta).catch(() => {});
    });
}

function heartbeat() {
    if (heartbeatInFlight) return heartbeatInFlight;
    heartbeatInFlight = (async () => {
        let reply = await request(statusRequestPayload());
        if (!reply.error && reply.data?.desiredProxy) {
            await applyDesiredProxy(reply.data.desiredProxy);
            reply = await request(statusRequestPayload());
        }
        if (!reply.error && Array.isArray(reply.data?.cleanupDownloadIds) && typeof chrome !== 'undefined' && chrome.downloads) {
            for (const cleanupId of reply.data.cleanupDownloadIds) {
                if (Number.isInteger(cleanupId) && cleanupId > 0) {
                    await chrome.downloads.removeFile(cleanupId).catch(() => {});
                    await chrome.downloads.erase({ id: cleanupId }).catch(() => {});
                }
            }
        }
        const proxyOk = isProxyStatusAllowed(reply);

        if (!reply.error && proxyOk && typeof chrome !== 'undefined' && chrome.cookies?.getAll) {
            syncSessionCookies(activeCookieSyncDomains, activeSessionCookiePrefixes).catch(() => {});
        }

        if (!reply.error && proxyOk && !reply.data?.maintenance) {
            if (reply.data?.downloadJob && !activeDownloadJob) {
                startDownloadJob(reply.data.downloadJob).catch(() => {});
            }
        } else if (activeDownloadJob && (reply.error || !proxyOk)) {
            await abortActiveDownload();
        }
        const badge = reply.error
            ? '!'
            : !proxyOk
                ? 'X'
                : activeDownloadJob ? '1' : '';
        if (typeof chrome !== 'undefined' && chrome.action?.setBadgeText) {
            await chrome.action.setBadgeText({ text: badge });
        }
    })().finally(() => {
        heartbeatInFlight = null;
    });
    return heartbeatInFlight;
}

export async function syncSessionCookies(domains = activeCookieSyncDomains, prefixes = activeSessionCookiePrefixes) {
    if (typeof chrome === 'undefined' || !chrome.cookies?.getAll) return;
    if (!Array.isArray(domains) || domains.length === 0) return;

    const ua = typeof navigator !== 'undefined' ? navigator.userAgent : null;
    for (const domain of domains) {
        if (typeof domain !== 'string' || !domain.trim()) continue;
        const cleanDomain = domain.trim().toLowerCase();
        const unpartitioned = await chrome.cookies.getAll({ domain: cleanDomain }).catch(() => []) || [];
        const partitioned = await chrome.cookies.getAll({
            domain: cleanDomain,
            partitionKey: { topLevelSite: `https://${cleanDomain}` },
        }).catch(() => []) || [];
        const allPartitioned = partitioned.length > 0
            ? partitioned
            : (await chrome.cookies.getAll({ domain: cleanDomain, partitionKey: {} }).catch(() => []) || []);
        const byName = new Map();
        for (const c of [...unpartitioned, ...allPartitioned]) {
            if (c && c.name) byName.set(c.name, c);
        }
        const cookies = Array.from(byName.values());
        if (cookies.length === 0) continue;

        const payload = buildSessionCookiePayload(cookies, cleanDomain, ua, prefixes);
        if (!payload) continue;
        const key = `${appliedGeneration ?? ''}|${payload.fingerprint}`;
        if (lastExportedCookieFingerprints.get(cleanDomain) === key) continue;
        const reply = await request({
            method: 'session_cookies',
            domain: payload.domain,
            cookie_header: payload.cookie_header,
            user_agent: payload.user_agent,
            expires_at: payload.expires_at,
        }).catch(() => null);
        if (reply && !reply.error) {
            lastExportedCookieFingerprints.set(cleanDomain, key);
        }
    }
}

function isIdleDiscardExcludedUrl(url) {
    if (typeof url !== 'string') return false;
    const normalized = url.trim().toLowerCase();
    if (!normalized) return false;
    return IDLE_DISCARD_EXCLUDED_URL_PREFIXES.some(prefix => normalized.startsWith(prefix));
}

export async function discardIdleTabs(deps = {}) {
    const tabsApi = deps.tabs || (typeof chrome !== 'undefined' ? chrome.tabs : undefined);
    const nowFn = deps.now || Date.now;
    const force = Boolean(deps.force);
    if (!tabsApi?.query || !tabsApi?.discard) return 0;

    const now = nowFn();
    if (!force && lastIdleDiscardAt !== null && now - lastIdleDiscardAt < IDLE_TAB_DISCARD_INTERVAL_MS) {
        return 0;
    }
    lastIdleDiscardAt = now;

    const tabs = await tabsApi.query({}).catch(() => []);
    if (!Array.isArray(tabs) || tabs.length === 0) return 0;

    let discardedCount = 0;
    for (const tab of tabs) {
        if (!tab || !Number.isInteger(tab.id) || tab.id < 0) continue;
        if (activeChallengeTabIds.has(tab.id)) continue;
        if (tab.active || tab.pinned || tab.audible || tab.discarded || tab.autoDiscardable === false) continue;
        if (tab.status === 'loading') continue;
        if (isIdleDiscardExcludedUrl(tab.url)) continue;

        const ok = await tabsApi.discard(tab.id).then(() => true).catch(() => false);
        if (ok) discardedCount += 1;
    }
    return discardedCount;
}

function ensureAlarm() {
    if (typeof chrome !== 'undefined' && chrome.alarms?.create) {
        chrome.alarms.create('heartbeat', { periodInMinutes: 1 });
    }
    if (!syncTimer) {
        syncTimer = setInterval(heartbeat, 3000);
    }
}

function start() {
    ensureAlarm();
    heartbeat();
}

export async function handleOffscreenControlMessage(message, requestFn = request) {
    const leaseAttempt = message.lease_attempt ?? activeDownloadJob?.job?.lease_attempt ?? null;
    const leaseToken = message.lease_token ?? activeDownloadJob?.job?.lease_token ?? null;
    switch (message.type) {
        case 'DOWNLOAD_HEADERS': {
            if (activeDownloadJob?.aborted && activeDownloadJob.job?.job_id === message.job_id) {
                return { abort: true, error: activeDownloadJob.redirectError || 'download_aborted' };
            }
            const reply = await requestFn({
                method: 'download_headers',
                job_id: message.job_id,
                lease_attempt: leaseAttempt,
                lease_token: leaseToken,
                http_status: message.http_status,
                content_type: message.content_type,
                content_length: message.content_length,
                filename: message.filename,
                accept_ranges: message.accept_ranges,
            });
            return normalizeProgressControlReply(reply);
        }
        case 'DOWNLOAD_PROGRESS': {
            if (activeDownloadJob?.aborted && activeDownloadJob.job?.job_id === message.job_id) {
                return { abort: true, error: activeDownloadJob.redirectError || 'download_aborted' };
            }
            const reply = await requestFn({
                method: 'download_progress',
                job_id: message.job_id,
                lease_attempt: leaseAttempt,
                lease_token: leaseToken,
                bytes_sent: message.bytes_sent,
                chunk_seq: message.chunk_seq,
            });
            return normalizeProgressControlReply(reply);
        }
        case 'DOWNLOAD_NEED_CHALLENGE': {
            if (activeDownloadJob?.aborted && activeDownloadJob.job?.job_id === message.job_id) {
                return { retrying: false, abort: true };
            }
            const current = activeDownloadJob;
            const chReply = await requestFn({
                method: 'download_need_challenge',
                job_id: message.job_id,
                lease_attempt: leaseAttempt,
                lease_token: leaseToken,
                http_status: message.http_status,
                reason: message.reason,
            });
            if (normalizeProgressControlReply(chReply).abort) {
                await cleanupActiveDownload();
                return { retrying: false, abort: true };
            }
            if (current && current.job.job_id === message.job_id && !current.challengeRetried) {
                current.challengeRetried = true;
                (async () => {
                    const resolved = await waitForChallengeResolution(current.job);
                    if (resolved && activeDownloadJob?.job?.job_id === message.job_id && !activeDownloadJob.aborted) {
                        await chrome.runtime.sendMessage({
                            target: 'offscreen',
                            type: 'START_DOWNLOAD',
                            job: current.job,
                        });
                        return;
                    }
                    await requestFn({
                        method: 'download_failed',
                        job_id: message.job_id,
                        lease_attempt: leaseAttempt,
                        lease_token: leaseToken,
                        error_code: 'challenge_blocked',
                        detail: 'Challenge did not resolve in browser tab',
                        http_status: message.http_status || 200,
                        retryable: true,
                        fallback_to_downloads_recommended: false,
                    });
                    await cleanupActiveDownload();
                })().catch(() => {});
                return { retrying: true };
            }
            await requestFn({
                method: 'download_failed',
                job_id: message.job_id,
                lease_attempt: leaseAttempt,
                lease_token: leaseToken,
                error_code: 'challenge_blocked',
                detail: 'Challenge did not resolve in browser tab',
                http_status: message.http_status || 200,
                retryable: true,
                fallback_to_downloads_recommended: false,
            });
            await cleanupActiveDownload();
            return { retrying: false };
        }
        case 'DOWNLOAD_DONE': {
            if (activeDownloadJob?.aborted && activeDownloadJob.job?.job_id === message.job_id) {
                return { ok: false, abort: true, error: activeDownloadJob.redirectError || 'download_aborted' };
            }
            const reply = await requestFn({
                method: 'download_done',
                job_id: message.job_id,
                lease_attempt: leaseAttempt,
                lease_token: leaseToken,
                mode: message.mode,
                bytes_transferred: message.bytes_transferred,
                sha256: message.sha256,
                filename: message.filename,
                content_type: message.content_type,
            });
            await cleanupActiveDownload();
            return reply?.data || { ok: !reply?.error };
        }
        case 'DOWNLOAD_FAILED': {
            const reply = await requestFn({
                method: 'download_failed',
                job_id: message.job_id,
                lease_attempt: leaseAttempt,
                lease_token: leaseToken,
                error_code: message.error_code,
                detail: message.detail,
                http_status: message.http_status,
                retryable: message.retryable,
                fallback_to_downloads_recommended: message.fallback_to_downloads_recommended,
            });
            await cleanupActiveDownload();
            return reply?.data || { ok: !reply?.error };
        }
        default:
            return { error: 'unknown_offscreen_message' };
    }
}

export function _setTestState({ downloadJob = undefined, clearWorkTabs = false, resetPort = false } = {}) {
    if (downloadJob !== undefined) {
        activeDownloadJob = downloadJob;
    }
    if (clearWorkTabs) {
        activeChallengeTabIds.clear();
        lastIdleDiscardAt = null;
    }
    if (resetPort) {
        port = undefined;
        pending.clear();
        stopTier2Heartbeat();
        if (reconnectTimer) {
            clearTimeout(reconnectTimer);
            reconnectTimer = null;
        }
    }
}

export function _getTestState() {
    return {
        activeDownloadJob,
        port,
    };
}

if (typeof chrome !== 'undefined' && chrome.runtime?.onInstalled) {
    chrome.runtime.onInstalled.addListener(start);
    chrome.runtime.onStartup.addListener(start);
    chrome.alarms.onAlarm.addListener(alarm => {
        if (alarm.name === 'heartbeat') {
            heartbeat();
            discardIdleTabs().catch(() => {});
        }
    });
    chrome.runtime.onMessage.addListener((message, _sender, sendResponse) => {
        if (!message || message.target !== 'background') return false;
        handleOffscreenControlMessage(message)
            .then(sendResponse)
            .catch(err => sendResponse({ error: String(err?.message || err) }));
        return true;
    });
    start();
}
