<?php

declare(strict_types=1);

namespace BrowseHub\Laravel\Http\Controllers;

use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Application\Tasks\MultipartUploadService;
use BrowseHub\Application\Tasks\UploadLockGuard;
use BrowseHub\Configuration\MultipartOptions;
use BrowseHub\Configuration\TasksOptions;
use BrowseHub\Contracts\Routing\AllowedHostsResolver;
use BrowseHub\Contracts\Storage\ArtifactStorage;
use BrowseHub\Domain\Enums\OperationKind;
use BrowseHub\Domain\Enums\TaskFailureOutcome;
use BrowseHub\Domain\Enums\TransferMode;
use BrowseHub\Errors\BrowseHubErrorCode;
use BrowseHub\Infrastructure\Eloquent\Task;
use BrowseHub\Infrastructure\Eloquent\Workstation;
use BrowseHub\Infrastructure\Repositories\TaskRepository;
use Illuminate\Contracts\Validation\Factory as ValidatorFactory;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use Illuminate\Http\Response;
use Illuminate\Validation\Rule;
use InvalidArgumentException;
use Packman\Attributes\Api;
use Throwable;

/**
 * Worker task leasing, heartbeat, failure reporting, streaming upload, and S3 multipart endpoints.
 */
#[Api(since: '1.0')]
final readonly class TaskController
{
    /** @var array<string, string> */
    private const array NO_STORE = ['Cache-Control' => 'no-store'];

    public function __construct(
        private WorkstationSyncService $sync,
        private TaskRepository $tasks,
        private ArtifactStorage $storage,
        private MultipartUploadService $multipart,
        private UploadLockGuard $uploadLock,
        private AllowedHostsResolver $allowedHosts,
        private TasksOptions $tasksOptions,
        private MultipartOptions $multipartOptions,
        private ValidatorFactory $validator,
    ) {}

    public function next(Request $request): Response|JsonResponse
    {
        if ($this->unsupportedProtocol($request)) {
            return $this->jsonError('Unsupported BrowseHub protocol version.', 426, BrowseHubErrorCode::ProtocolUnsupported->wireCode());
        }

        $workstation = $this->authenticate($request);
        if ($workstation instanceof JsonResponse) {
            return $workstation;
        }

        /** @var array<string, mixed> $validated */
        $validated = $this->validator->make($request->all(), [
            'profile_name' => ['required', 'string', 'regex:/^[a-z0-9-]{1,48}$/'],
            'route_pool_key' => ['nullable', 'string', 'min:1', 'max:128'],
            'lease_seconds' => ['nullable', 'integer', 'min:60', 'max:'.$this->tasksOptions->maxLeaseSeconds],
            'applied_generation' => ['nullable', 'string', 'max:128'],
            'allowed_operations' => ['nullable', 'array'],
            'allowed_operations.*' => ['required', 'string', Rule::in(OperationKind::values())],
        ])->validate();

        $profileName = is_string($validated['profile_name'] ?? null) ? $validated['profile_name'] : '';
        $requestedPool = is_string($validated['route_pool_key'] ?? null) && $validated['route_pool_key'] !== ''
            ? $validated['route_pool_key']
            : null;
        $appliedGeneration = is_string($validated['applied_generation'] ?? null) ? $validated['applied_generation'] : null;
        $leaseSeconds = is_int($validated['lease_seconds'] ?? null)
            ? $validated['lease_seconds']
            : $this->tasksOptions->defaultLeaseSeconds;

        /** @var list<string> $allowedOps */
        $allowedOps = is_array($validated['allowed_operations'] ?? null) && $validated['allowed_operations'] !== []
            ? array_values(array_filter($validated['allowed_operations'], is_string(...)))
            : OperationKind::values();

        $eligibility = $this->sync->checkClaimEligibility(
            $workstation->id,
            $profileName,
            $requestedPool,
            $appliedGeneration,
        );

        if (! $eligibility['eligible'] || $eligibility['pool_keys'] === []) {
            return response()->noContent(204, self::NO_STORE);
        }

        $claimed = $this->tasks->claimNext(
            workstationId: $workstation->id,
            profileName: $profileName,
            poolKeys: $eligibility['pool_keys'],
            allowedOperations: $allowedOps,
            bindingNamespace: $eligibility['namespace'],
            leaseSeconds: $leaseSeconds,
            directOnly: $eligibility['direct_only'],
        );

        if (! $claimed instanceof Task) {
            return response()->noContent(204, self::NO_STORE);
        }

        return response()->json([
            'task' => [
                'id' => $claimed->id,
                'consumer_key' => $claimed->consumer_key,
                'operation_kind' => $claimed->operation_kind->value,
                'namespace' => $claimed->namespace,
                'target_url' => $claimed->target_url,
                'referer_url' => $claimed->referer_url,
                'allowed_redirect_hosts' => $this->allowedHosts->resolveForUrl($claimed->target_url, $claimed),
                'expected_filename' => $claimed->expected_filename,
                'max_bytes' => $claimed->max_bytes,
                'allow_html' => $claimed->allow_html,
                'challenge_profile_key' => $claimed->challenge_profile_key,
                'route_pool_key' => $claimed->route_pool_key,
                'lease_attempt' => $claimed->attempts,
                'lease_until' => $claimed->lease_until?->setTimezone('UTC')->format('Y-m-d\TH:i:s\Z'),
                's3_multipart_enabled' => $this->multipart->isEnabled(),
                's3_part_size_bytes' => $this->multipartOptions->partSizeBytes,
                's3_max_bytes' => $this->multipartOptions->maxBytes,
                'context_payload' => $claimed->context_payload,
            ],
        ], 200, self::NO_STORE);
    }

    public function heartbeat(Request $request, string $task): JsonResponse
    {
        if ($this->unsupportedProtocol($request)) {
            return $this->jsonError('Unsupported BrowseHub protocol version.', 426, BrowseHubErrorCode::ProtocolUnsupported->wireCode());
        }

        $workstation = $this->authenticate($request);
        if ($workstation instanceof JsonResponse) {
            return $workstation;
        }

        /** @var array<string, mixed> $validated */
        $validated = $this->validator->make($request->all(), [
            'profile_name' => ['required', 'string', 'regex:/^[a-z0-9-]{1,48}$/'],
            'lease_attempt' => ['nullable', 'integer', 'min:1', 'max:2147483647'],
            'bytes_transferred' => ['nullable', 'integer', 'min:0'],
            'lease_seconds' => ['nullable', 'integer', 'min:60', 'max:'.$this->tasksOptions->maxLeaseSeconds],
        ])->validate();

        $leaseAttempt = $this->resolveLeaseAttempt($request, $validated['lease_attempt'] ?? null);
        if ($leaseAttempt === null) {
            return $this->jsonError('Valid positive X-BrowseHub-Lease-Attempt header is required.', 422, BrowseHubErrorCode::InvalidLeaseAttempt->wireCode());
        }

        $canonicalTaskId = strtolower(trim($task));
        $profileName = is_string($validated['profile_name'] ?? null) ? $validated['profile_name'] : '';
        $bytesTransferred = is_int($validated['bytes_transferred'] ?? null) ? $validated['bytes_transferred'] : null;
        $leaseSeconds = is_int($validated['lease_seconds'] ?? null)
            ? $validated['lease_seconds']
            : $this->tasksOptions->defaultLeaseSeconds;

        $result = $this->tasks->renewLease($canonicalTaskId, $workstation->id, $profileName, $leaseAttempt, $leaseSeconds, $bytesTransferred);

        if ($result['outcome'] === 'renewed') {
            $this->uploadLock->renewForLease($canonicalTaskId, $workstation->id, $profileName, $leaseAttempt);
        }

        return match ($result['outcome']) {
            'not_found' => $this->jsonError('Task not found.', 404),
            'forbidden' => $this->jsonError('Task belongs to another workstation or profile.', 403),
            'lease_superseded' => $this->jsonError('Task lease superseded or inactive.', 409, BrowseHubErrorCode::LeaseSuperseded->wireCode()),
            'renewed' => response()->json([
                'task_id' => $canonicalTaskId,
                'lease_until' => $result['lease_until'] ?? null,
            ], 200, self::NO_STORE),
        };
    }

    public function fail(Request $request, string $task): JsonResponse
    {
        if ($this->unsupportedProtocol($request)) {
            return $this->jsonError('Unsupported BrowseHub protocol version.', 426, BrowseHubErrorCode::ProtocolUnsupported->wireCode());
        }

        $workstation = $this->authenticate($request);
        if ($workstation instanceof JsonResponse) {
            return $workstation;
        }

        /** @var array<string, mixed> $validated */
        $validated = $this->validator->make($request->all(), [
            'error_code' => ['required', 'string', 'max:64', 'regex:/^[a-z0-9_.-]+$/'],
            'detail' => ['nullable', 'string', 'max:2000'],
            'retryable' => ['required', 'boolean'],
            'profile_name' => ['required', 'string', 'regex:/^[a-z0-9-]{1,48}$/'],
            'lease_attempt' => ['nullable', 'integer', 'min:1', 'max:2147483647'],
        ])->validate();

        $leaseAttempt = $this->resolveLeaseAttempt($request, $validated['lease_attempt'] ?? null);
        if ($leaseAttempt === null) {
            return $this->jsonError('Valid positive X-BrowseHub-Lease-Attempt header is required.', 422, BrowseHubErrorCode::InvalidLeaseAttempt->wireCode());
        }

        $canonicalTaskId = strtolower(trim($task));
        $errorCode = is_string($validated['error_code'] ?? null) ? $validated['error_code'] : '';
        $detail = is_string($validated['detail'] ?? null) ? $validated['detail'] : null;
        $retryable = (bool) ($validated['retryable'] ?? false);
        $profileName = is_string($validated['profile_name'] ?? null) ? $validated['profile_name'] : '';

        $result = $this->tasks->recordFailure(
            taskId: $canonicalTaskId,
            workstationId: $workstation->id,
            profileName: $profileName,
            leaseAttempt: $leaseAttempt,
            errorCode: $errorCode,
            detail: $detail,
            retryable: $retryable,
        );

        return match ($result->outcome) {
            TaskFailureOutcome::NotFound => $this->jsonError('Task not found.', 404),
            TaskFailureOutcome::Forbidden => $this->jsonError('Task belongs to another workstation or profile.', 403),
            TaskFailureOutcome::LeaseSuperseded => $this->jsonError('Task lease superseded or inactive.', 409, BrowseHubErrorCode::LeaseSuperseded->wireCode()),
            TaskFailureOutcome::Requeued, TaskFailureOutcome::Failed => response()->json([
                'task_id' => $canonicalTaskId,
                'status' => $result->transitionedStatus()->value,
                'attempts' => $result->transitionedAttempts(),
            ], 200, self::NO_STORE),
        };
    }

    public function upload(Request $request, string $task): JsonResponse
    {
        if ($this->unsupportedProtocol($request)) {
            return $this->jsonError('Unsupported BrowseHub protocol version.', 426, BrowseHubErrorCode::ProtocolUnsupported->wireCode());
        }

        $workstation = $this->authenticate($request);
        if ($workstation instanceof JsonResponse) {
            return $workstation;
        }

        $contentType = strtolower(trim($request->header('Content-Type', '')));
        if (! str_starts_with($contentType, 'application/octet-stream')) {
            return $this->jsonError('Content-Type must be application/octet-stream.', 422, BrowseHubErrorCode::InvalidContentType->wireCode());
        }

        $headerSha256 = $request->header('X-Content-SHA256', '');
        if (preg_match('/^[0-9a-f]{64}$/D', $headerSha256) !== 1) {
            return $this->jsonError('Valid lowercase X-Content-SHA256 header is required.', 422, BrowseHubErrorCode::InvalidSha256Header->wireCode());
        }

        $transferMode = $request->header('X-Transfer-Mode', '');
        if (TransferMode::tryFrom($transferMode) === null) {
            return $this->jsonError('Invalid X-Transfer-Mode header.', 422, BrowseHubErrorCode::InvalidTransferMode->wireCode());
        }

        $rawProfile = $request->header('X-Profile-Name');
        if (! is_string($rawProfile) || preg_match('/^[a-z0-9-]{1,48}$/', $rawProfile) !== 1) {
            return $this->jsonError('Valid X-Profile-Name header is required.', 422, BrowseHubErrorCode::InvalidProfileName->wireCode());
        }

        $leaseAttempt = $this->resolveLeaseAttempt($request, null);
        if ($leaseAttempt === null) {
            return $this->jsonError('Valid positive X-BrowseHub-Lease-Attempt header is required.', 422, BrowseHubErrorCode::InvalidLeaseAttempt->wireCode());
        }

        $contentLengthHeader = $request->header('Content-Length');
        if (! is_string($contentLengthHeader) || trim($contentLengthHeader) === '') {
            return $this->jsonError('Content-Length header is required.', 411, BrowseHubErrorCode::LengthRequired->wireCode());
        }
        $trimmedLength = trim($contentLengthHeader);
        if (! ctype_digit($trimmedLength)) {
            return $this->jsonError('Invalid Content-Length header.', 422, BrowseHubErrorCode::InvalidContentLength->wireCode());
        }
        $declaredLength = (int) $trimmedLength;
        if ($declaredLength < 1) {
            return $this->jsonError('Empty upload payload.', 422, BrowseHubErrorCode::UpstreamEmptyBody->wireCode());
        }

        $decodedFilename = null;
        $rawFilenameB64 = $request->header('X-Filename-Base64');
        if (is_string($rawFilenameB64) && $rawFilenameB64 !== '') {
            $decoded = base64_decode($rawFilenameB64, true);
            if ($decoded === false) {
                return $this->jsonError('Invalid X-Filename-Base64 header.', 422, BrowseHubErrorCode::InvalidFilenameHeader->wireCode());
            }
            $decodedFilename = $this->sanitizeFilename($decoded);
        }

        $canonicalTaskId = strtolower(trim($task));
        $uploadClaim = $this->uploadLock->acquire($canonicalTaskId, $workstation->id, $rawProfile, $leaseAttempt);
        if ($uploadClaim === null) {
            return $this->jsonError('Another upload is already in progress for this task.', 409, BrowseHubErrorCode::UploadInProgress->wireCode());
        }

        $inputStream = null;
        $staged = null;
        $committed = false;

        try {
            $preCheck = $this->tasks->checkUploadOwnership($canonicalTaskId, $workstation->id, $rawProfile, $leaseAttempt);
            if ($preCheck['outcome'] !== 'ok' || ! isset($preCheck['task'])) {
                return $this->ownershipError($preCheck['outcome']);
            }

            $taskModel = $preCheck['task'];
            $effectiveMaxBytes = min($taskModel->max_bytes, $this->tasksOptions->defaultMaxBytes);
            if ($declaredLength > $effectiveMaxBytes) {
                return $this->jsonError('Payload exceeds max_bytes ceiling.', 413, BrowseHubErrorCode::PayloadTooLarge->wireCode());
            }

            $inputStream = $request->getContent(asResource: true);
            if (! is_resource($inputStream)) {
                return $this->jsonError('Request input stream unavailable.', 422, BrowseHubErrorCode::StreamUnavailable->wireCode());
            }

            $httpMime = $request->header('X-Http-Content-Type', '');
            try {
                $staged = $this->storage->stageStream(
                    task: $taskModel,
                    stream: $inputStream,
                    expectedBytes: $declaredLength,
                    expectedSha256: $headerSha256,
                    filename: $decodedFilename,
                    mime: $httpMime !== '' ? $httpMime : null,
                );
            } catch (InvalidArgumentException $exception) {
                $code = $exception->getMessage();
                $standard = BrowseHubErrorCode::fromWireCode($code);

                return match ($standard) {
                    BrowseHubErrorCode::PayloadTooLarge => $this->jsonError('Payload exceeds max_bytes ceiling.', $standard->defaultStatus(), $standard->wireCode()),
                    BrowseHubErrorCode::Sha256Mismatch => $this->jsonError('Payload SHA-256 mismatch.', $standard->defaultStatus(), $standard->wireCode()),
                    BrowseHubErrorCode::UpstreamEmptyBody => $this->jsonError('Empty upload payload.', $standard->defaultStatus(), $standard->wireCode()),
                    BrowseHubErrorCode::ChallengeBlocked => $this->jsonError('Target blocked by challenge gate.', $standard->defaultStatus(), $standard->wireCode()),
                    BrowseHubErrorCode::UpstreamErrorPage => $this->jsonError('Upstream error page rejected.', $standard->defaultStatus(), $standard->wireCode()),
                    default => $this->jsonError(
                        'Challenge or unexpected HTML payload rejected.',
                        422,
                        preg_match('/^[a-z0-9_.-]{1,64}$/D', $code) === 1
                            ? $code
                            : BrowseHubErrorCode::ChallengeOrHtmlPayload->wireCode(),
                    ),
                };
            }

            $persisted = $this->tasks->markUploaded(
                taskId: $canonicalTaskId,
                workstationId: $workstation->id,
                profileName: $rawProfile,
                leaseAttempt: $leaseAttempt,
                staged: $staged,
                transportTier: $transferMode,
                multipart: false,
                uploadOperationId: $uploadClaim->operationId,
            );

            if ($persisted['outcome'] !== 'uploaded' || ! isset($persisted['artifact'])) {
                return $this->ownershipError($persisted['outcome']);
            }

            $committed = true;
            $artifact = $persisted['artifact'];

            return response()->json([
                'task_id' => $canonicalTaskId,
                'artifact_ref' => $artifact->artifactRef,
                'size_bytes' => $artifact->sizeBytes,
                'sha256' => $artifact->sha256,
                'detected_extension' => $artifact->detectedExtension,
            ], 200, self::NO_STORE);
        } finally {
            if (is_resource($inputStream)) {
                fclose($inputStream);
            }
            if ($staged !== null && ! $committed) {
                try {
                    $this->storage->cleanupStaged($staged);
                } catch (Throwable) {
                    // Best-effort cleanup of uncommitted staging artifact.
                }
            }
            $this->uploadLock->releaseClaim($uploadClaim);
        }
    }

    public function multipartStart(Request $request, string $task): JsonResponse
    {
        if ($this->unsupportedProtocol($request)) {
            return $this->jsonError('Unsupported BrowseHub protocol version.', 426, BrowseHubErrorCode::ProtocolUnsupported->wireCode());
        }

        $workstation = $this->authenticate($request);
        if ($workstation instanceof JsonResponse) {
            return $workstation;
        }

        if (! $this->multipart->isEnabled()) {
            return $this->jsonError('Direct multipart uploads are disabled.', 404, BrowseHubErrorCode::MultipartDisabled->wireCode());
        }

        /** @var array<string, mixed> $data */
        $data = $this->validator->make($request->all(), [
            'profile_name' => ['required', 'string', 'regex:/^[a-z0-9-]{1,48}$/'],
            'lease_attempt' => ['nullable', 'integer', 'min:1', 'max:2147483647'],
            'size_bytes' => ['required', 'integer', 'min:1', 'max:'.$this->multipartOptions->maxBytes],
            'sha256' => ['required', 'string', 'regex:/^[0-9a-f]{64}$/D'],
            'part_sha256' => ['required', 'array', 'list', 'min:1', 'max:64'],
            'part_sha256.*' => ['required', 'string', 'regex:/^[A-Za-z0-9+\/]{42}[AEIMQUYcgkosw048]=$/D'],
            'transfer_mode' => ['required', 'string', Rule::in(TransferMode::values())],
            'filename' => ['nullable', 'string', 'max:255'],
            'content_type' => ['nullable', 'string', 'max:255'],
        ])->validate();

        $leaseAttempt = $this->resolveLeaseAttempt($request, $data['lease_attempt'] ?? null);
        if ($leaseAttempt === null) {
            return $this->jsonError('Valid positive X-BrowseHub-Lease-Attempt header is required.', 422, BrowseHubErrorCode::InvalidLeaseAttempt->wireCode());
        }

        $bytes = is_int($data['size_bytes'] ?? null) ? $data['size_bytes'] : 0;
        $profileName = is_string($data['profile_name'] ?? null) ? $data['profile_name'] : '';
        $sha256 = is_string($data['sha256'] ?? null) ? $data['sha256'] : '';
        $transferMode = is_string($data['transfer_mode'] ?? null) ? $data['transfer_mode'] : '';
        /** @var list<string> $checksums */
        $checksums = $data['part_sha256'];
        if (count($checksums) !== $this->multipart->partCount($bytes)) {
            return $this->jsonError('Unexpected multipart part count.', 422, BrowseHubErrorCode::InvalidPartCount->wireCode());
        }

        $canonicalTaskId = strtolower(trim($task));
        $uploadClaim = $this->uploadLock->acquire($canonicalTaskId, $workstation->id, $profileName, $leaseAttempt);
        if ($uploadClaim === null) {
            return $this->jsonError('Another upload is already in progress for this task.', 409, BrowseHubErrorCode::UploadInProgress->wireCode());
        }

        try {
            $result = $this->multipart->start(
                taskId: $canonicalTaskId,
                workstationId: $workstation->id,
                profileName: $profileName,
                leaseAttempt: $leaseAttempt,
                bytes: $bytes,
                sha256: $sha256,
                checksums: $checksums,
                transferMode: $transferMode,
                filename: $this->sanitizeFilename(is_string($data['filename'] ?? null) ? $data['filename'] : ''),
                contentType: is_string($data['content_type'] ?? null) ? $data['content_type'] : '',
                globalMaxBytes: $this->tasksOptions->defaultMaxBytes,
                uploadOperationId: $uploadClaim->operationId,
            );

            return match ($result['outcome']) {
                'not_found' => $this->jsonError('Task not found.', 404),
                'forbidden' => $this->jsonError('Task belongs to another workstation or profile.', 403),
                'lease_superseded' => $this->jsonError('Task lease superseded or inactive.', 409, BrowseHubErrorCode::LeaseSuperseded->wireCode()),
                'upload_in_progress' => $this->jsonError('Another upload is already in progress for this task.', 409, BrowseHubErrorCode::UploadInProgress->wireCode()),
                'conflict' => $this->jsonError('Multipart session parameters changed.', 409, BrowseHubErrorCode::MultipartConflict->wireCode()),
                'payload_too_large' => $this->jsonError('Payload exceeds max_bytes ceiling.', 413, BrowseHubErrorCode::PayloadTooLarge->wireCode()),
                'ok' => response()->json([
                    'session_id' => $result['session_id'] ?? null,
                    'parts' => $result['parts'] ?? [],
                ], 200, self::NO_STORE),
            };
        } finally {
            $this->uploadLock->releaseClaim($uploadClaim);
        }
    }

    public function multipartComplete(Request $request, string $task): JsonResponse
    {
        if ($this->unsupportedProtocol($request)) {
            return $this->jsonError('Unsupported BrowseHub protocol version.', 426, BrowseHubErrorCode::ProtocolUnsupported->wireCode());
        }

        $workstation = $this->authenticate($request);
        if ($workstation instanceof JsonResponse) {
            return $workstation;
        }

        /** @var array<string, mixed> $data */
        $data = $this->validator->make($request->all(), [
            'session_id' => ['required', 'uuid'],
            'profile_name' => ['required', 'string', 'regex:/^[a-z0-9-]{1,48}$/'],
            'lease_attempt' => ['nullable', 'integer', 'min:1', 'max:2147483647'],
        ])->validate();

        $leaseAttempt = $this->resolveLeaseAttempt($request, $data['lease_attempt'] ?? null);
        if ($leaseAttempt === null) {
            return $this->jsonError('Valid positive X-BrowseHub-Lease-Attempt header is required.', 422, BrowseHubErrorCode::InvalidLeaseAttempt->wireCode());
        }

        $sessionId = is_string($data['session_id'] ?? null) ? $data['session_id'] : '';
        $profileName = is_string($data['profile_name'] ?? null) ? $data['profile_name'] : '';

        $canonicalTaskId = strtolower(trim($task));
        $uploadClaim = $this->uploadLock->acquire($canonicalTaskId, $workstation->id, $profileName, $leaseAttempt);
        if ($uploadClaim === null) {
            return $this->jsonError('Another upload is already in progress for this task.', 409, BrowseHubErrorCode::UploadInProgress->wireCode());
        }

        try {
            $result = $this->multipart->complete(
                taskId: $canonicalTaskId,
                sessionId: $sessionId,
                workstationId: $workstation->id,
                profileName: $profileName,
                leaseAttempt: $leaseAttempt,
                globalMaxBytes: $this->tasksOptions->defaultMaxBytes,
                uploadOperationId: $uploadClaim->operationId,
            );

            return match ($result['outcome']) {
                'not_found' => $this->jsonError('Task not found.', 404),
                'multipart_not_found' => $this->jsonError('Multipart session not found.', 404, BrowseHubErrorCode::MultipartNotFound->wireCode()),
                'forbidden' => $this->jsonError('Task belongs to another workstation or profile.', 403),
                'lease_superseded' => $this->jsonError('Task lease superseded or inactive.', 409, BrowseHubErrorCode::LeaseSuperseded->wireCode()),
                'upload_in_progress' => $this->jsonError('Another upload is already in progress for this task.', 409, BrowseHubErrorCode::UploadInProgress->wireCode()),
                'payload_too_large' => $this->jsonError('Payload exceeds max_bytes ceiling.', 413, BrowseHubErrorCode::PayloadTooLarge->wireCode()),
                'multipart_incomplete' => $this->jsonError($result['error'] ?? 'Multipart upload is incomplete.', 422, BrowseHubErrorCode::MultipartIncomplete->wireCode()),
                'validation_failed' => $this->jsonError(
                    $result['validation']->detail ?? 'Payload validation failed.',
                    422,
                    $result['validation']->errorCode ?? BrowseHubErrorCode::ChallengeOrHtmlPayload->wireCode(),
                ),
                'cached', 'uploaded' => response()->json($result['receipt'] ?? [], 200, self::NO_STORE),
            };
        } finally {
            $this->uploadLock->releaseClaim($uploadClaim);
        }
    }

    private function authenticate(Request $request): Workstation|JsonResponse
    {
        $workstation = $this->sync->authenticateWorkstation((string) $request->bearerToken());
        if (! $workstation instanceof Workstation) {
            return $this->jsonError('Unauthorized workstation.', 401);
        }

        if (! $workstation->enabled) {
            return $this->jsonError('Workstation is disabled.', 403, BrowseHubErrorCode::WorkstationDisabled->wireCode());
        }

        return $workstation;
    }

    private function resolveLeaseAttempt(Request $request, mixed $bodyFallback): ?int
    {
        $header = $request->header('X-BrowseHub-Lease-Attempt');
        if (is_string($header) && trim($header) !== '') {
            $trimmed = trim($header);
            if (! ctype_digit($trimmed) || strlen($trimmed) > 10) {
                return null;
            }
            $parsed = (int) $trimmed;

            return $parsed >= 1 && $parsed <= 2147483647 ? $parsed : null;
        }

        if (is_int($bodyFallback) && $bodyFallback >= 1 && $bodyFallback <= 2147483647) {
            return $bodyFallback;
        }

        return null;
    }

    private function ownershipError(string $outcome): JsonResponse
    {
        return match ($outcome) {
            'not_found' => $this->jsonError('Task not found.', 404),
            'forbidden' => $this->jsonError('Task belongs to another workstation or profile.', 403),
            'upload_in_progress' => $this->jsonError('Another upload is already in progress for this task.', 409, BrowseHubErrorCode::UploadInProgress->wireCode()),
            default => $this->jsonError('Task lease superseded or inactive.', 409, BrowseHubErrorCode::LeaseSuperseded->wireCode()),
        };
    }

    private function unsupportedProtocol(Request $request): bool
    {
        $version = $request->header('X-BrowseHub-Protocol');

        return is_string($version) && $version !== '' && $version !== '1';
    }

    private function jsonError(string $message, int $status, ?string $code = null): JsonResponse
    {
        $payload = ['error' => $message];
        if ($code !== null) {
            $payload['code'] = $code;
        }

        return response()->json($payload, $status, self::NO_STORE);
    }

    private function sanitizeFilename(string $raw): ?string
    {
        $cleaned = preg_replace('/[\x00-\x1F\x7F]+/', '', trim($raw)) ?? '';
        $candidate = basename(str_replace('\\', '/', $cleaned));
        if (in_array($candidate, ['', '.', '..'], true) || strlen($candidate) > 255 || ! mb_check_encoding($candidate, 'UTF-8')) {
            return null;
        }

        return $candidate;
    }
}
