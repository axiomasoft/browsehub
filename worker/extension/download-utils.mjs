export const MAX_CHUNK_BYTES = 4 * 1024 * 1024;
export const DEFAULT_PREFIX_BYTES = 8 * 1024;
export const MIN_PREFIX_BYTES = 512;
export const MAX_PREFIX_BYTES = 65536;
export const MAX_MARKERS_PER_LIST = 32;
export const MAX_TITLE_LEN = 256;
export const MAX_REDIRECTS = 10;
export const HEARTBEAT_INTERVAL_MS = 8500;
export const STALL_TIMEOUT_MS = 30_000;
export const MIN_TIER1_SPEED_BYTES_PER_SEC = 0.85 * 1024 * 1024;

export function isLoopbackHttpUrl(rawUrl) {
    if (typeof rawUrl !== 'string' || !rawUrl.trim()) return false;
    try {
        const parsed = new URL(rawUrl);
        return parsed.protocol === 'http:'
            && (parsed.hostname === '127.0.0.1' || parsed.hostname === 'localhost');
    } catch {
        return false;
    }
}

export function filterProxyBypassList(rawBypass) {
    if (!Array.isArray(rawBypass)) return [];
    const out = [];
    for (const item of rawBypass) {
        if (typeof item !== 'string') continue;
        const trimmed = item.trim();
        if (!trimmed) continue;
        const tokens = trimmed.split(/[,;]/).map(t => t.trim()).filter(Boolean);
        if (tokens.some(t => t.toLowerCase() === '<-loopback>')) {
            continue;
        }
        out.push(trimmed);
    }
    return out;
}

export function isAllowedRedirectUrl(location, currentUrl, allowedHosts, allowHttp = false) {
    if (typeof location !== 'string' || !location.trim()) {
        return { allowed: false, url: null, reason: 'empty_redirect_location' };
    }
    let resolved;
    try {
        resolved = new URL(location, currentUrl);
    } catch {
        return { allowed: false, url: null, reason: 'invalid_redirect_url' };
    }
    const protoOk = resolved.protocol === 'https:' || (allowHttp && resolved.protocol === 'http:');
    if (!protoOk) {
        return { allowed: false, url: null, reason: 'disallowed_redirect_protocol' };
    }
    const host = resolved.hostname.toLowerCase();
    const allowSet = new Set(
        (Array.isArray(allowedHosts) ? allowedHosts : [])
            .filter(h => typeof h === 'string' && h.trim() !== '')
            .map(h => h.trim().toLowerCase()),
    );
    if (!allowSet.has(host)) {
        return { allowed: false, url: resolved.href, reason: 'redirect_host_not_allowed:' + host };
    }
    return { allowed: true, url: resolved.href, reason: null };
}

function extractTitleTruncated(text) {
    const lower = text.toLowerCase();
    const openIdx = lower.indexOf('<title');
    if (openIdx === -1) return null;
    const gtIdx = lower.indexOf('>', openIdx);
    if (gtIdx === -1) return null;
    const closeIdx = lower.indexOf('</title>', gtIdx + 1);
    if (closeIdx === -1) return null;
    const raw = text.slice(gtIdx + 1, closeIdx).trim();
    if (!raw) return null;
    return raw.slice(0, MAX_TITLE_LEN);
}

function headerMatches(headers, targetName, targetValueLower) {
    if (!headers || !targetName) return false;
    const needle = targetName.toLowerCase();
    if (Array.isArray(headers)) {
        for (const entry of headers) {
            if (!Array.isArray(entry) || entry.length < 2) continue;
            if (String(entry[0]).toLowerCase() === needle && String(entry[1]).toLowerCase().includes(targetValueLower)) {
                return true;
            }
        }
        return false;
    }
    if (typeof headers.get === 'function') {
        const val = headers.get(targetName);
        return typeof val === 'string' && val.toLowerCase().includes(targetValueLower);
    }
    if (typeof headers === 'object') {
        for (const [k, v] of Object.entries(headers)) {
            if (k.toLowerCase() === needle && String(v).toLowerCase().includes(targetValueLower)) {
                return true;
            }
        }
    }
    return false;
}

function hasCookiePrefix(cookieHeader, prefixLower) {
    if (typeof cookieHeader !== 'string' || !cookieHeader.trim()) return false;
    for (const part of cookieHeader.split(';')) {
        const eq = part.indexOf('=');
        const name = (eq === -1 ? part : part.slice(0, eq)).trim().toLowerCase();
        if (name && name.startsWith(prefixLower)) {
            return true;
        }
    }
    return false;
}

function markerMatches(marker, lowerText, title, options) {
    if (!marker || typeof marker.type !== 'string') return false;
    switch (marker.type) {
        case 'substring_ci': {
            if (typeof marker.value !== 'string' || !marker.value) return false;
            return lowerText.includes(marker.value.toLowerCase());
        }
        case 'title_regex': {
            if (typeof marker.value !== 'string' || !marker.value || !title) return false;
            try {
                return new RegExp(marker.value, 'i').test(title);
            } catch {
                return false;
            }
        }
        case 'cookie_required': {
            if (typeof marker.value !== 'string' || !marker.value.trim()) return false;
            if (typeof options.cookies !== 'string') return false;
            return !hasCookiePrefix(options.cookies, marker.value.trim().toLowerCase());
        }
        case 'header_ci': {
            if (typeof marker.name !== 'string' || typeof marker.value !== 'string') return false;
            return headerMatches(options.headers, marker.name, marker.value.toLowerCase());
        }
        case 'status_in': {
            if (!Array.isArray(marker.values) || typeof options.status !== 'number') return false;
            return marker.values.includes(options.status);
        }
        default:
            // Unknown marker types are ignored for forward compatibility.
            return false;
    }
}

function isHtmlPayload(sliceBytes, contentType = '') {
    const ct = typeof contentType === 'string' ? contentType.toLowerCase().trim() : '';
    if (ct.startsWith('text/html') || ct.startsWith('application/xhtml+xml')) {
        return true;
    }
    const decoded = new TextDecoder('utf-8', { fatal: false }).decode(sliceBytes);
    const stripped = decoded.replace(/^\uFEFF/, '').trimStart().toLowerCase();
    return stripped.startsWith('<!doctype html') || stripped.startsWith('<html');
}

export function verdictToErrorCode(verdict) {
    switch (verdict) {
        case 'empty_body':
            return 'upstream_empty_body';
        case 'challenge_required':
            return 'challenge_blocked';
        case 'upstream_error_page':
            return 'upstream_error_page';
        case 'unexpected_html':
            return 'challenge_or_html_payload';
        default:
            return null;
    }
}

/**
 * Classifies an initial response prefix according to a ChallengeProfile v1.
 * Verdict priority: empty_body -> challenge_required -> upstream_error_page -> unexpected_html -> ok.
 */
export function classifyDownloadPrefix(
    bytes,
    contentType = '',
    challengeProfile = null,
    allowHtml = false,
    options = {},
) {
    if (!(bytes instanceof Uint8Array) || bytes.byteLength === 0) {
        return 'empty_body';
    }

    const profile = challengeProfile && typeof challengeProfile === 'object' ? challengeProfile : {};
    const rawPrefixBytes = Number.isInteger(profile.body_prefix_bytes)
        ? profile.body_prefix_bytes
        : DEFAULT_PREFIX_BYTES;
    const prefixLimit = Math.min(Math.max(rawPrefixBytes, MIN_PREFIX_BYTES), MAX_PREFIX_BYTES);
    const slice = bytes.subarray(0, Math.min(bytes.byteLength, prefixLimit));
    const text = new TextDecoder('utf-8', { fatal: false }).decode(slice);
    const lowerText = text.toLowerCase();
    const title = extractTitleTruncated(text);

    const challengeMarkers = Array.isArray(profile.challenge_markers)
        ? profile.challenge_markers.slice(0, MAX_MARKERS_PER_LIST)
        : [];
    if (challengeMarkers.some(m => markerMatches(m, lowerText, title, options))) {
        return 'challenge_required';
    }

    const allowMarker = typeof profile.allow_html_marker === 'string' && profile.allow_html_marker.trim()
        ? profile.allow_html_marker.trim().toLowerCase()
        : null;
    const allowMarkerMatched = allowMarker !== null && lowerText.includes(allowMarker);

    if (!allowMarkerMatched) {
        const errorMarkers = Array.isArray(profile.error_page_markers)
            ? profile.error_page_markers.slice(0, MAX_MARKERS_PER_LIST)
            : [];
        if (errorMarkers.some(m => markerMatches(m, lowerText, title, options))) {
            return 'upstream_error_page';
        }
    }

    const disallowHtmlWhenBinary = profile.disallow_html_when_binary !== undefined
        ? Boolean(profile.disallow_html_when_binary)
        : true;
    if (!allowHtml && disallowHtmlWhenBinary && isHtmlPayload(slice, contentType)) {
        return 'unexpected_html';
    }

    return 'ok';
}

function stripControlChars(value) {
    let out = '';
    for (let i = 0; i < value.length; i++) {
        const code = value.charCodeAt(i);
        if (code > 0x1F && code !== 0x7F) {
            out += value[i];
        }
    }
    return out;
}

export function parseContentDispositionFilename(header) {
    if (typeof header !== 'string' || !header.trim()) return null;
    const starMatch = header.match(/filename\*\s*=\s*(?:UTF-8''|utf-8'')([^;\r\n]+)/i);
    let raw;
    if (starMatch && starMatch[1]) {
        try {
            raw = decodeURIComponent(starMatch[1].trim().replace(/^"|"$/g, ''));
        } catch {
            raw = starMatch[1].trim().replace(/^"|"$/g, '');
        }
    } else {
        const quoted = header.match(/filename\s*=\s*"([^"\r\n]+)"/i);
        const unquoted = quoted ? null : header.match(/filename\s*=\s*([^;\r\n]+)/i);
        raw = quoted?.[1] ?? unquoted?.[1] ?? null;
    }
    if (!raw) return null;
    const cleaned = stripControlChars(raw).trim();
    const base = cleaned.replace(/\\/g, '/').split('/').pop() || '';
    if (!base || base === '.' || base === '..' || base.length > 255) {
        return null;
    }
    return base;
}

export function validateContentRange(header, expectedOffset) {
    if (typeof header !== 'string') return false;
    const match = header.trim().match(/^bytes\s+(\d+)-(\d+)\/(\d+|\*)$/i);
    if (!match) return false;
    const start = Number(match[1]);
    const end = Number(match[2]);
    return Number.isSafeInteger(start) && start === expectedOffset && end >= start;
}

export function isProxyStatusAllowed(reply) {
    return Boolean(
        reply
        && !reply.error
        && typeof reply.data?.proxy?.status === 'string'
        && ['applied', 'unmanaged', 'pending_drain'].includes(reply.data.proxy.status),
    );
}

export function normalizeProgressControlReply(reply) {
    if (!reply || reply.error || !reply.data || typeof reply.data !== 'object') {
        return {
            abort: true,
            error: reply?.error || 'control_plane_unavailable',
        };
    }
    return {
        ...reply.data,
        abort: Boolean(reply.data.abort),
    };
}

export function sanitizeBasename(raw, jobId = '') {
    if (typeof raw !== 'string') return null;
    const base = stripControlChars(raw).trim().replace(/\\/g, '/').split('/').pop()?.trim() || '';
    if (!base || base === '.' || base === '..') {
        return null;
    }
    const lower = base.toLowerCase();
    const jobLower = typeof jobId === 'string' ? jobId.trim().toLowerCase() : '';
    if (
        jobLower
        && (lower === `${jobLower}.bin`
            || lower === `${jobLower}.part`
            || lower === `${jobLower}.tier2.part`)
    ) {
        return null;
    }
    if (base.length > 255) {
        return base.slice(0, 255);
    }
    return base;
}

export function isTier2DangerSafe(danger) {
    return danger === 'safe';
}

export function evaluateTier2CompletionItem(item, job, allowHttp = false) {
    if (!item || !isTier2DangerSafe(item.danger)) {
        return {
            ok: false,
            errorCode: 'protect_quarantined',
            detail: 'Browser Protect danger=' + (item?.danger ?? 'unknown'),
            retryable: false,
        };
    }
    const finalUrl = item.finalUrl || item.url;
    if (finalUrl && job?.target_url && finalUrl !== job.target_url) {
        const verdict = isAllowedRedirectUrl(
            finalUrl,
            job.target_url,
            job.allowed_redirect_hosts,
            allowHttp,
        );
        if (!verdict.allowed) {
            return {
                ok: false,
                errorCode: 'redirect_disallowed',
                detail: verdict.reason || 'Tier-2 redirect host outside allowlist',
                retryable: false,
            };
        }
    }
    return { ok: true, errorCode: null, detail: null, retryable: false };
}

const MAX_DNR_EXACT_REGEX_URL_LEN = 256;

function escapeRegex(str) {
    return str.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

export function buildDownloadRefererRule(ruleId, targetUrl, refererUrl, resourceTypes) {
    if (!targetUrl || !refererUrl) return null;
    let parsed;
    try {
        parsed = new URL(targetUrl);
    } catch {
        return null;
    }
    const normalized = parsed.href;
    let condition;
    if (normalized.length <= MAX_DNR_EXACT_REGEX_URL_LEN) {
        condition = {
            regexFilter: `^${escapeRegex(normalized)}$`,
            isUrlFilterCaseSensitive: true,
            resourceTypes,
        };
    } else if (!/[*^|]/.test(normalized)) {
        condition = {
            urlFilter: `|${normalized}|`,
            isUrlFilterCaseSensitive: true,
            resourceTypes,
        };
    } else {
        condition = {
            regexFilter: `^${escapeRegex(parsed.origin + parsed.pathname)}(?:\\?|#|$)`,
            isUrlFilterCaseSensitive: true,
            resourceTypes,
        };
    }
    return {
        id: ruleId,
        priority: 10,
        action: {
            type: 'modifyHeaders',
            requestHeaders: [{
                header: 'Referer',
                operation: 'set',
                value: refererUrl,
            }],
        },
        condition,
    };
}

export function buildRedirectAllowRules(baseRuleId, targetUrl, allowedHosts, resourceTypes, allowHttp = false) {
    const normalizedHosts = [...new Set(
        (Array.isArray(allowedHosts) ? allowedHosts : [])
            .filter(h => typeof h === 'string' && h.trim() !== '')
            .map(h => h.trim().toLowerCase().replace(/^\[|\]$/g, ''))
            .filter(Boolean),
    )];
    let parsedTarget = null;
    if (typeof targetUrl === 'string' && targetUrl.trim() !== '') {
        try {
            parsedTarget = new URL(targetUrl);
        } catch {
            parsedTarget = null;
        }
    }
    if (!parsedTarget && normalizedHosts.length === 0) {
        return [];
    }

    const urlFilters = [
        '|chrome-extension://',
        '|http://127.0.0.1/',
        '|http://127.0.0.1:',
        '|https://127.0.0.1/',
        '|https://127.0.0.1:',
        '|http://localhost/',
        '|http://localhost:',
        '|https://localhost/',
        '|https://localhost:',
    ];

    const schemes = allowHttp ? ['https', 'http'] : ['https'];
    for (const host of normalizedHosts) {
        for (const scheme of schemes) {
            urlFilters.push(`|${scheme}://${host}/`);
            urlFilters.push(`|${scheme}://${host}:`);
        }
    }

    if (parsedTarget) {
        const targetHost = parsedTarget.hostname.toLowerCase().replace(/^\[|\]$/g, '');
        const targetScheme = parsedTarget.protocol.replace(/:$/, '').toLowerCase();
        const coveredByHosts = schemes.includes(targetScheme) && normalizedHosts.includes(targetHost);
        if (!coveredByHosts) {
            urlFilters.push(`|${parsedTarget.origin}${parsedTarget.pathname}`);
        }
    }

    const uniqueFilters = [...new Set(urlFilters)];
    return uniqueFilters.map((urlFilter, idx) => ({
        id: baseRuleId + idx,
        priority: 2,
        action: { type: 'allow' },
        condition: {
            tabIds: [-1],
            urlFilter,
            isUrlFilterCaseSensitive: true,
            resourceTypes,
        },
    }));
}

export function buildRedirectBlockRule(ruleId, allowedHosts, resourceTypes, targetUrl = null) {
    const hasHosts = Array.isArray(allowedHosts) && allowedHosts.some(h => typeof h === 'string' && h.trim() !== '');
    if (!hasHosts && !targetUrl) return null;
    return {
        id: ruleId,
        priority: 1,
        action: { type: 'block' },
        condition: {
            tabIds: [-1],
            urlFilter: '*',
            isUrlFilterCaseSensitive: true,
            resourceTypes,
        },
    };
}

export class RedirectTracker {
    constructor(allowedHosts, allowHttp = false, maxRedirects = MAX_REDIRECTS) {
        this.allowedHosts = allowedHosts;
        this.allowHttp = allowHttp;
        this.maxRedirects = maxRedirects;
        this.hopsByRequest = new Map();
    }

    recordRedirect(requestId, fromUrl, toUrl) {
        const key = String(requestId);
        const hops = (this.hopsByRequest.get(key) || 0) + 1;
        this.hopsByRequest.set(key, hops);
        if (this.hopsByRequest.size > 200) {
            const oldest = this.hopsByRequest.keys().next().value;
            if (oldest !== undefined) this.hopsByRequest.delete(oldest);
        }
        if (hops > this.maxRedirects) {
            return { allowed: false, url: toUrl || null, reason: 'maximum_redirects_exceeded' };
        }
        return isAllowedRedirectUrl(toUrl, fromUrl, this.allowedHosts, this.allowHttp);
    }

    clearRequest(requestId) {
        this.hopsByRequest.delete(String(requestId));
    }

    reset() {
        this.hopsByRequest.clear();
    }
}

export function buildSessionCookiePayload(
    cookies,
    domain,
    userAgent = null,
    sessionCookiePrefixes = [],
) {
    if (!Array.isArray(cookies) || cookies.length === 0 || !domain) {
        return null;
    }
    const prefixes = Array.isArray(sessionCookiePrefixes)
        ? sessionCookiePrefixes
            .filter(p => typeof p === 'string' && p.trim() !== '')
            .map(p => p.trim().toLowerCase())
        : [];
    const pairs = [];
    let sessionAuthPresent = prefixes.length === 0;
    let earliestAuthExp = null;

    for (const c of cookies) {
        if (!c || typeof c.name !== 'string' || typeof c.value !== 'string') continue;
        const name = c.name.trim();
        const value = c.value.trim();
        if (!name || !value || /[\r\n;]/.test(name) || /[\r\n;]/.test(value)) continue;
        pairs.push(`${name}=${value}`);
        const lower = name.toLowerCase();
        if (prefixes.some(prefix => lower.startsWith(prefix))) {
            sessionAuthPresent = true;
            if (typeof c.expirationDate === 'number' && Number.isFinite(c.expirationDate) && c.expirationDate > 0) {
                const exp = Math.floor(c.expirationDate);
                earliestAuthExp = earliestAuthExp === null ? exp : Math.min(earliestAuthExp, exp);
            }
        }
    }

    if (pairs.length === 0 || !sessionAuthPresent) {
        return null;
    }

    pairs.sort();
    const cookieHeader = pairs.join('; ');
    return {
        domain,
        cookie_header: cookieHeader,
        user_agent: typeof userAgent === 'string' && userAgent.trim() ? userAgent.trim() : null,
        expires_at: earliestAuthExp,
        session_auth_present: sessionAuthPresent,
        fingerprint: `${domain}|${earliestAuthExp ?? ''}|${cookieHeader}`,
    };
}
