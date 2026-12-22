import {
    DEFAULT_PREFIX_BYTES,
    HEARTBEAT_INTERVAL_MS,
    MAX_CHUNK_BYTES,
    MAX_PREFIX_BYTES,
    MAX_REDIRECTS,
    MIN_PREFIX_BYTES,
    MIN_TIER1_SPEED_BYTES_PER_SEC,
    STALL_TIMEOUT_MS,
    classifyDownloadPrefix,
    isAllowedRedirectUrl,
    isLoopbackHttpUrl,
    parseContentDispositionFilename,
    sanitizeBasename,
    validateContentRange,
    verdictToErrorCode,
} from './download-utils.mjs';

const activeControllers = new Map();

export class DownloadError extends Error {
    constructor(errorCode, detail, { httpStatus = null, retryable = true, fallbackRecommended = false } = {}) {
        super(detail || errorCode);
        this.errorCode = errorCode;
        this.httpStatus = httpStatus;
        this.retryable = retryable;
        this.fallbackRecommended = fallbackRecommended;
    }
}

export async function fetchWithValidatedRedirects(
    targetUrl,
    allowedHosts,
    signal,
    extraHeaders = {},
    fetchFn = globalThis.fetch,
) {
    let currentUrl = targetUrl;
    const allowHttp = isLoopbackHttpUrl(currentUrl);

    for (let hop = 0; hop <= MAX_REDIRECTS; hop++) {
        const res = await fetchFn(currentUrl, {
            method: 'GET',
            credentials: 'include',
            redirect: 'follow',
            signal,
            headers: extraHeaders,
        });

        if (res.type === 'opaqueredirect') {
            throw new DownloadError('redirect_disallowed', 'Opaque redirect rejected', {
                httpStatus: 302,
                retryable: false,
            });
        }

        if ([301, 302, 303, 307, 308].includes(res.status)) {
            if (hop >= MAX_REDIRECTS) {
                throw new DownloadError('redirect_disallowed', 'Maximum redirect hops exceeded', {
                    httpStatus: res.status,
                    retryable: false,
                });
            }
            const location = res.headers?.get?.('location');
            const verdict = isAllowedRedirectUrl(location, currentUrl, allowedHosts, allowHttp);
            if (!verdict.allowed || !verdict.url) {
                throw new DownloadError('redirect_disallowed', verdict.reason || 'Redirect host outside allowlist', {
                    httpStatus: res.status,
                    retryable: false,
                });
            }
            currentUrl = verdict.url;
            continue;
        }

        const observedUrl = typeof res.url === 'string' && res.url ? res.url : currentUrl;
        if (res.redirected || observedUrl !== currentUrl) {
            const verdict = isAllowedRedirectUrl(observedUrl, currentUrl, allowedHosts, allowHttp);
            if (!verdict.allowed || !verdict.url) {
                if (res.body?.cancel) {
                    try { await res.body.cancel(); } catch {}
                }
                throw new DownloadError('redirect_disallowed', verdict.reason || 'Redirect host outside allowlist', {
                    httpStatus: res.status || 302,
                    retryable: false,
                });
            }
            return { response: res, finalUrl: verdict.url };
        }

        return { response: res, finalUrl: currentUrl };
    }

    throw new DownloadError('redirect_disallowed', 'Redirect loop exceeded', { retryable: false });
}

async function sendToBackground(payload) {
    return await chrome.runtime.sendMessage({ ...payload, target: 'background' });
}

async function abortIngest(upload, reason, fetchFn = globalThis.fetch) {
    if (!upload || !upload.endpoint || !upload.bearer_token) return;
    try {
        await fetchFn(`${upload.endpoint}/abort`, {
            method: 'POST',
            headers: {
                Authorization: `Bearer ${upload.bearer_token}`,
                'Content-Type': 'application/json',
            },
            body: JSON.stringify({ reason: String(reason || 'aborted').slice(0, 200) }),
        });
    } catch {
        // Best-effort abort cleanup.
    }
}

async function putChunk(upload, seq, offset, chunkView, signal, fetchFn = globalThis.fetch) {
    const res = await fetchFn(`${upload.endpoint}/chunks/${seq}`, {
        method: 'PUT',
        signal,
        headers: {
            Authorization: `Bearer ${upload.bearer_token}`,
            'Content-Type': 'application/octet-stream',
            'X-Chunk-Offset': String(offset),
        },
        body: chunkView,
    });

    if (res.status === 204) {
        return;
    }
    if (res.status === 413) {
        throw new DownloadError('payload_too_large', 'Ingest rejected chunk with 413', {
            httpStatus: 413,
            retryable: false,
        });
    }
    if (res.status === 422) {
        throw new DownloadError('challenge_blocked', 'Ingest prefix guard rejected payload', {
            httpStatus: 422,
            retryable: true,
        });
    }
    if (res.status === 401) {
        throw new DownloadError('browser_timeout', 'Ingest Bearer token expired or rejected (401)', {
            httpStatus: 401,
            retryable: true,
        });
    }
    throw new DownloadError('source_unavailable', `Local ingest PUT failed with HTTP ${res.status}`, {
        httpStatus: res.status,
        retryable: true,
        fallbackRecommended: true,
    });
}

async function commitIngest(upload, totalBytes, expectedContentLength, filename, contentType, signal, fetchFn = globalThis.fetch) {
    const res = await fetchFn(`${upload.endpoint}/commit`, {
        method: 'POST',
        signal,
        headers: {
            Authorization: `Bearer ${upload.bearer_token}`,
            'Content-Type': 'application/json',
        },
        body: JSON.stringify({
            total_bytes: totalBytes,
            expected_content_length: expectedContentLength,
            filename,
            content_type: contentType,
        }),
    });

    if (!res.ok) {
        throw new DownloadError('source_unavailable', `Local ingest commit failed with HTTP ${res.status}`, {
            httpStatus: res.status,
            retryable: true,
        });
    }
    return await res.json();
}

export async function runTier1Download(job, deps = {}) {
    const fetchFn = deps.fetch || globalThis.fetch;
    const sendFn = deps.sendToBackground || sendToBackground;
    const stallTimeoutMs = Number.isFinite(deps.stallTimeoutMs) && deps.stallTimeoutMs > 0
        ? deps.stallTimeoutMs
        : STALL_TIMEOUT_MS;
    const heartbeatIntervalMs = Number.isFinite(deps.heartbeatIntervalMs) && deps.heartbeatIntervalMs > 0
        ? deps.heartbeatIntervalMs
        : HEARTBEAT_INTERVAL_MS;

    const jobId = job.job_id;
    const leaseAttempt = job.lease_attempt ?? null;
    const leaseToken = job.lease_token ?? null;
    const upload = job.upload;
    const challengeProfile = job.challenge_profile || null;
    const rawPrefix = challengeProfile?.body_prefix_bytes;
    const prefixLimit = Number.isInteger(rawPrefix)
        ? Math.min(Math.max(rawPrefix, MIN_PREFIX_BYTES), MAX_PREFIX_BYTES)
        : DEFAULT_PREFIX_BYTES;

    if (!jobId || !job.target_url || !upload?.endpoint || !upload?.bearer_token) {
        await sendFn({
            type: 'DOWNLOAD_FAILED',
            job_id: jobId || '',
            lease_attempt: leaseAttempt,
            lease_token: leaseToken,
            error_code: 'source_unavailable',
            detail: 'Invalid JOB_START descriptor for mv3_loopback',
            http_status: null,
            retryable: false,
            fallback_to_downloads_recommended: false,
        });
        return;
    }

    const controller = new AbortController();
    activeControllers.set(jobId, controller);
    const { signal } = controller;

    let committedBytes = 0;
    let seq = 0;
    let ingestAborted = false;
    let skipAbortOnExit = false;
    let stalled = false;
    let stallTimer = null;
    const startedAt = Date.now();

    const clearStallDeadline = () => {
        if (stallTimer !== null) {
            clearTimeout(stallTimer);
            stallTimer = null;
        }
    };

    const armStallDeadline = () => {
        clearStallDeadline();
        return new Promise((_, reject) => {
            stallTimer = setTimeout(() => {
                stalled = true;
                controller.abort();
                const err = new DownloadError(
                    'browser_timeout',
                    `No stream progress within ${stallTimeoutMs}ms stall deadline`,
                    { retryable: true, fallbackRecommended: true },
                );
                reject(err);
            }, stallTimeoutMs);
        });
    };

    const awaitWithStallDeadline = async promise => {
        const stallPromise = armStallDeadline();
        promise.catch(() => {});
        try {
            return await Promise.race([promise, stallPromise]);
        } finally {
            clearStallDeadline();
        }
    };

    const heartbeatTimer = setInterval(() => {
        sendFn({
            type: 'DOWNLOAD_PROGRESS',
            job_id: jobId,
            lease_attempt: leaseAttempt,
            lease_token: leaseToken,
            bytes_sent: committedBytes,
            chunk_seq: seq,
        })
            .then(reply => {
                if (!reply || reply.error || reply.abort) {
                    controller.abort();
                }
            })
            .catch(() => {
                controller.abort();
            });
    }, heartbeatIntervalMs);

    try {
        const chunkLimit = Math.min(upload.chunk_bytes || MAX_CHUNK_BYTES, MAX_CHUNK_BYTES);
        const maxBytes = Number(job.max_bytes) || 268_435_456;
        const chunkBuf = new Uint8Array(chunkLimit);
        let filled = 0;

        let { response, finalUrl } = await awaitWithStallDeadline(
            fetchWithValidatedRedirects(
                job.target_url,
                job.allowed_redirect_hosts,
                signal,
                {},
                fetchFn,
            ),
        );

        if (response.status === 404) {
            throw new DownloadError('http_404', 'Source returned HTTP 404', {
                httpStatus: 404,
                retryable: false,
            });
        }
        if (response.status === 403) {
            throw new DownloadError('http_403', 'Source returned HTTP 403', {
                httpStatus: 403,
                retryable: true,
            });
        }
        if (response.status !== 200) {
            throw new DownloadError('source_unavailable', `Source returned HTTP ${response.status}`, {
                httpStatus: response.status,
                retryable: true,
                fallbackRecommended: response.status < 500,
            });
        }

        const contentType = response.headers.get('content-type') || 'application/octet-stream';
        const rawLen = response.headers.get('content-length');
        const contentLength = rawLen && /^\d+$/.test(rawLen.trim()) ? Number(rawLen.trim()) : null;
        if (contentLength === 0) {
            throw new DownloadError('upstream_empty_body', 'Source returned 0-byte Content-Length', {
                httpStatus: 200,
                retryable: true,
            });
        }
        if (contentLength !== null && contentLength > maxBytes) {
            throw new DownloadError('payload_too_large', `Content-Length ${contentLength} exceeds max_bytes ${maxBytes}`, {
                httpStatus: 200,
                retryable: false,
            });
        }

        const etag = response.headers.get('etag');
        const acceptRanges = response.headers.get('accept-ranges') || 'none';
        const filename = parseContentDispositionFilename(response.headers.get('content-disposition'))
            || sanitizeBasename(job.expected_filename, jobId);

        if (!response.body) {
            throw new DownloadError('upstream_empty_body', 'Response body stream is null', {
                httpStatus: 200,
                retryable: true,
            });
        }

        let reader = response.body.getReader();
        let headersSent = false;
        let rangeRetries = 0;

        const verifyPrefixAndAnnounce = async () => {
            if (headersSent) return;
            const verdict = classifyDownloadPrefix(
                chunkBuf.subarray(0, filled),
                contentType,
                challengeProfile,
                Boolean(job.allow_html),
                { status: response.status, headers: response.headers },
            );
            if (verdict === 'challenge_required') {
                skipAbortOnExit = true;
                try {
                    await reader.cancel();
                } catch {}
                await sendFn({
                    type: 'DOWNLOAD_NEED_CHALLENGE',
                    job_id: jobId,
                    lease_attempt: leaseAttempt,
                    lease_token: leaseToken,
                    http_status: response.status,
                    reason: 'challenge_required',
                });
                return 'challenge';
            }
            const errCode = verdictToErrorCode(verdict);
            if (errCode) {
                throw new DownloadError(errCode, `Payload rejected (${verdict})`, {
                    httpStatus: response.status,
                    retryable: true,
                });
            }
            const hdrReply = await sendFn({
                type: 'DOWNLOAD_HEADERS',
                job_id: jobId,
                lease_attempt: leaseAttempt,
                lease_token: leaseToken,
                http_status: 200,
                content_type: contentType,
                content_length: contentLength,
                filename,
                accept_ranges: acceptRanges,
            });
            if (!hdrReply || hdrReply.error || hdrReply.abort) {
                throw new DownloadError('browser_timeout', 'Lease lost during download_headers', {
                    retryable: false,
                });
            }
            headersSent = true;
            return 'ok';
        };

        const flushBuffer = async () => {
            if (filled === 0) return;
            await putChunk(upload, seq, committedBytes, chunkBuf.subarray(0, filled), signal, fetchFn);
            committedBytes += filled;
            seq += 1;
            filled = 0;

            const elapsedSec = (Date.now() - startedAt) / 1000;
            if (elapsedSec >= 15 && committedBytes > 0) {
                const speed = committedBytes / elapsedSec;
                const remainingBytes = contentLength !== null ? Math.max(0, contentLength - committedBytes) : 0;
                const estRemainingSec = speed > 0 ? remainingBytes / speed : Infinity;
                if (speed < MIN_TIER1_SPEED_BYTES_PER_SEC && (contentLength === null || estRemainingSec > 200)) {
                    throw new DownloadError(
                        'browser_timeout',
                        `Sustained Tier-1 speed ${Math.round(speed)} B/s below 0.85 MiB/s threshold`,
                        { retryable: true, fallbackRecommended: true },
                    );
                }
            }
        };

        while (true) {
            let chunkRead;
            try {
                chunkRead = await awaitWithStallDeadline(reader.read());
            } catch (readErr) {
                if (stalled) {
                    try { await reader.cancel(); } catch {}
                    throw readErr instanceof DownloadError
                        ? readErr
                        : new DownloadError('browser_timeout', 'Stream stalled with no progress', {
                            retryable: true,
                            fallbackRecommended: true,
                        });
                }
                if (signal.aborted) {
                    throw new DownloadError('browser_timeout', 'Download aborted by signal', { retryable: false });
                }
                if (committedBytes > 0 && rangeRetries < 2) {
                    rangeRetries += 1;
                    filled = 0;
                    const rangeHeaders = { Range: `bytes=${committedBytes}-` };
                    if (etag) {
                        rangeHeaders['If-Range'] = etag;
                    }
                    const resumed = await awaitWithStallDeadline(
                        fetchWithValidatedRedirects(
                            finalUrl,
                            job.allowed_redirect_hosts,
                            signal,
                            rangeHeaders,
                            fetchFn,
                        ),
                    );
                    if (
                        resumed.response.status === 206
                        && validateContentRange(resumed.response.headers.get('content-range'), committedBytes)
                        && resumed.response.body
                    ) {
                        reader = resumed.response.body.getReader();
                        continue;
                    }
                    if (resumed.response.status === 200) {
                        await abortIngest(upload, 'range_resume_returned_200', fetchFn);
                        ingestAborted = true;
                        throw new DownloadError('source_unavailable', 'Range resume returned 200; restart from offset 0 required', {
                            httpStatus: 200,
                            retryable: true,
                            fallbackRecommended: rangeRetries >= 2,
                        });
                    }
                }
                throw new DownloadError('source_unavailable', String(readErr?.message || readErr), {
                    retryable: true,
                    fallbackRecommended: true,
                });
            }

            if (chunkRead.done) {
                if (!headersSent) {
                    if (filled === 0) {
                        throw new DownloadError('upstream_empty_body', 'Source returned empty 0-byte body', {
                            httpStatus: 200,
                            retryable: true,
                        });
                    }
                    const status = await verifyPrefixAndAnnounce();
                    if (status === 'challenge') return;
                }
                await flushBuffer();
                break;
            }

            const value = chunkRead.value;
            let cursor = 0;
            while (cursor < value.byteLength) {
                if (committedBytes + filled + (value.byteLength - cursor) > maxBytes) {
                    throw new DownloadError('payload_too_large', `Stream exceeded max_bytes ${maxBytes}`, {
                        retryable: false,
                    });
                }
                const space = chunkLimit - filled;
                const take = Math.min(space, value.byteLength - cursor);
                chunkBuf.set(value.subarray(cursor, cursor + take), filled);
                filled += take;
                cursor += take;

                if (!headersSent && filled >= prefixLimit) {
                    const status = await verifyPrefixAndAnnounce();
                    if (status === 'challenge') return;
                }

                if (filled === chunkLimit) {
                    if (!headersSent) {
                        const status = await verifyPrefixAndAnnounce();
                        if (status === 'challenge') return;
                    }
                    await flushBuffer();
                }
            }
        }

        const committed = await commitIngest(upload, committedBytes, contentLength, filename, contentType, signal, fetchFn);
        skipAbortOnExit = true;
        await sendFn({
            type: 'DOWNLOAD_DONE',
            job_id: jobId,
            lease_attempt: leaseAttempt,
            lease_token: leaseToken,
            mode: 'mv3_loopback',
            bytes_transferred: committed.bytes,
            sha256: committed.sha256,
            filename,
            content_type: contentType,
        });
    } catch (err) {
        if (!ingestAborted && !skipAbortOnExit) {
            await abortIngest(upload, err?.errorCode || err?.message || 'download_failed', fetchFn);
        }
        const errorCode = err instanceof DownloadError ? err.errorCode : 'source_unavailable';
        const httpStatus = err instanceof DownloadError ? err.httpStatus : null;
        const retryable = err instanceof DownloadError ? err.retryable : true;
        const fallbackRecommended = err instanceof DownloadError
            ? err.fallbackRecommended
            : err?.name === 'TypeError';
        await sendFn({
            type: 'DOWNLOAD_FAILED',
            job_id: jobId,
            lease_attempt: leaseAttempt,
            lease_token: leaseToken,
            error_code: errorCode,
            detail: String(err?.message || err).slice(0, 500),
            http_status: httpStatus,
            retryable,
            fallback_to_downloads_recommended: fallbackRecommended,
        });
    } finally {
        clearStallDeadline();
        clearInterval(heartbeatTimer);
        activeControllers.delete(jobId);
        if (upload && typeof upload === 'object') {
            upload.bearer_token = '';
        }
    }
}

export function handleOffscreenMessage(message, deps = {}) {
    if (!message || message.target !== 'offscreen') return null;
    if (message.type === 'START_DOWNLOAD' && message.job) {
        const runPromise = runTier1Download(message.job, deps).catch(() => {});
        return { ok: true, runPromise };
    }
    if (message.type === 'ABORT_DOWNLOAD' && message.job_id) {
        const ctrl = activeControllers.get(message.job_id);
        if (ctrl) ctrl.abort();
        return { ok: true, aborted: Boolean(ctrl) };
    }
    return null;
}

if (typeof document !== 'undefined' && typeof chrome !== 'undefined' && chrome.runtime?.onMessage) {
    chrome.runtime.onMessage.addListener((message, _sender, sendResponse) => {
        const handled = handleOffscreenMessage(message);
        if (handled) {
            sendResponse({ ok: handled.ok });
        }
        return false;
    });
}
