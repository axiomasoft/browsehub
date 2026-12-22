<?php

declare(strict_types=1);

namespace BrowseHub\Application\Tasks;

use BrowseHub\Contracts\Challenges\ChallengeProfileProvider;
use BrowseHub\Contracts\Challenges\PayloadValidator;
use BrowseHub\Contracts\Storage\ArtifactStorage;
use BrowseHub\Contracts\Storage\MultipartArtifactStorage;
use BrowseHub\Domain\Dto\CompletedMultipart;
use BrowseHub\Domain\Dto\PayloadValidationResult;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Errors\BrowseHubErrorCode;
use BrowseHub\Infrastructure\Challenges\ChallengeProfileValidator;
use BrowseHub\Infrastructure\Eloquent\Task;
use BrowseHub\Infrastructure\Repositories\TaskRepository;
use DomainException;
use finfo;
use Illuminate\Support\Str;
use InvalidArgumentException;
use Packman\Attributes\Api;
use Throwable;

/**
 * Orchestrates 2-phase S3 multipart staging (`start` / `complete`) under fencing (I2) and prefix validation.
 */
#[Api(since: '1.0')]
final readonly class MultipartUploadService
{
    public function __construct(
        private TaskRepository $tasks,
        private MultipartArtifactStorage $storage,
        private PayloadValidator $validator,
        private ?ArtifactStorage $artifactStorage = null,
        private ?ChallengeProfileProvider $challengeProfiles = null,
    ) {}

    public function isEnabled(): bool
    {
        return $this->storage->isEnabled();
    }

    public function partCount(int $bytes): int
    {
        $partSize = $this->storage->partSizeBytes();

        return intdiv($bytes + $partSize - 1, $partSize);
    }

    /**
     * @param  list<string>  $checksums
     * @return array{outcome: 'ok'|'not_found'|'forbidden'|'lease_superseded'|'upload_in_progress'|'conflict'|'payload_too_large', session_id?: string, parts?: list<array{number: int, bytes: int, url: string, headers: array<string, string>}>}
     */
    public function start(
        string $taskId,
        string $workstationId,
        string $profileName,
        int $leaseAttempt,
        int $bytes,
        string $sha256,
        array $checksums,
        string $transferMode,
        ?string $filename,
        string $contentType,
        int $globalMaxBytes,
        ?string $uploadOperationId = null,
    ): array {
        $ownership = $this->tasks->checkUploadOwnership($taskId, $workstationId, $profileName, $leaseAttempt);
        if ($ownership['outcome'] !== 'ok' || ! isset($ownership['task'])) {
            return ['outcome' => $ownership['outcome']];
        }

        $task = $ownership['task'];
        $effectiveMax = min($task->max_bytes, $globalMaxBytes, $this->storage->maxBytes());
        if ($bytes > $effectiveMax) {
            return ['outcome' => 'payload_too_large'];
        }

        $intent = [
            'attempt' => $leaseAttempt,
            'workstation' => $workstationId,
            'profile' => $profileName,
            'bytes' => $bytes,
            'sha256' => $sha256,
            'checksums' => $checksums,
            'transfer_mode' => $transferMode,
            'filename' => $filename,
            'content_type' => $contentType,
        ];

        $existing = $task->multipart_upload;
        if (
            is_array($existing)
            && ($existing['attempt'] ?? null) === $leaseAttempt
            && is_int($existing['expires_at'] ?? null)
            && $existing['expires_at'] > time()
        ) {
            $storedIntent = array_replace($intent, array_intersect_key($existing, $intent));
            if ($storedIntent !== $intent) {
                return ['outcome' => 'conflict'];
            }

            /** @var string $sessionId */
            $sessionId = $existing['session_id'];
            /** @var string $key */
            $key = $existing['key'];
            /** @var string $uploadId */
            $uploadId = $existing['upload_id'];
            $expiresAt = $existing['expires_at'];

            return [
                'outcome' => 'ok',
                'session_id' => $sessionId,
                'parts' => $this->storage->signedParts($key, $uploadId, $bytes, $checksums, $expiresAt),
            ];
        }

        if (is_array($existing) && is_string($existing['key'] ?? null) && is_string($existing['upload_id'] ?? null)) {
            try {
                $this->storage->abort($existing['key'], $existing['upload_id']);
                $this->storage->deleteStaging($existing['key']);
            } catch (Throwable) {
                // Best effort cleanup of superseded staging session.
            }
        }

        $sessionId = (string) Str::uuid();
        $stagingKey = sprintf('staging/%s/%d/%s', $taskId, $leaseAttempt, $sessionId);
        $uploadId = $this->storage->start($stagingKey);
        $expiresAt = time() + $this->storage->uploadTtlSeconds();

        $session = $intent + [
            'session_id' => $sessionId,
            'key' => $stagingKey,
            'upload_id' => $uploadId,
            'expires_at' => $expiresAt,
        ];

        if (! $this->tasks->saveMultipartSession($taskId, $workstationId, $profileName, $leaseAttempt, $session, $uploadOperationId)) {
            try {
                $this->storage->abort($stagingKey, $uploadId);
            } catch (Throwable) {
                // Best effort abort on lease race.
            }

            if ($uploadOperationId !== null && $this->tasks->isUploadLockHeldByOther($taskId, $uploadOperationId)) {
                return ['outcome' => 'upload_in_progress'];
            }

            return ['outcome' => 'lease_superseded'];
        }

        return [
            'outcome' => 'ok',
            'session_id' => $sessionId,
            'parts' => $this->storage->signedParts($stagingKey, $uploadId, $bytes, $checksums, $expiresAt),
        ];
    }

    /**
     * @return array{
     *     outcome: 'uploaded'|'cached'|'not_found'|'forbidden'|'lease_superseded'|'upload_in_progress'|'multipart_not_found'|'multipart_incomplete'|'validation_failed'|'payload_too_large',
     *     receipt?: array<string, mixed>,
     *     validation?: PayloadValidationResult,
     *     error?: string,
     * }
     */
    public function complete(
        string $taskId,
        string $sessionId,
        string $workstationId,
        string $profileName,
        int $leaseAttempt,
        int $globalMaxBytes,
        ?string $uploadOperationId = null,
    ): array {
        $task = $this->tasks->findById($taskId);
        if (! $task instanceof Task) {
            return ['outcome' => 'not_found'];
        }

        $session = $task->multipart_upload;
        if (! is_array($session) || ($session['session_id'] ?? null) !== $sessionId) {
            $ownership = $this->tasks->checkUploadOwnership($taskId, $workstationId, $profileName, $leaseAttempt);
            if ($ownership['outcome'] !== 'ok') {
                return ['outcome' => $ownership['outcome']];
            }

            return ['outcome' => 'multipart_not_found'];
        }

        if (($session['attempt'] ?? null) !== $leaseAttempt) {
            return ['outcome' => 'lease_superseded'];
        }

        if (($session['workstation'] ?? null) !== $workstationId || ($session['profile'] ?? null) !== $profileName) {
            return ['outcome' => 'forbidden'];
        }

        if (is_array($session['receipt'] ?? null)) {
            /** @var array<string, mixed> $receipt */
            $receipt = $session['receipt'];

            return ['outcome' => 'cached', 'receipt' => $receipt];
        }

        $ownership = $this->tasks->checkUploadOwnership($taskId, $workstationId, $profileName, $leaseAttempt);
        if ($ownership['outcome'] !== 'ok') {
            $this->bestEffortAbortAndDelete($session);

            return ['outcome' => $ownership['outcome']];
        }
        if (! isset($ownership['task'])) {
            $this->bestEffortAbortAndDelete($session);

            return ['outcome' => 'lease_superseded'];
        }

        if (! is_int($session['expires_at'] ?? null) || $session['expires_at'] <= time()) {
            $this->bestEffortAbortAndDelete($session);

            return ['outcome' => 'lease_superseded'];
        }

        /** @var int $bytes */
        $bytes = $session['bytes'];
        /** @var string $sha256 */
        $sha256 = $session['sha256'];
        /** @var string $stagingKey */
        $stagingKey = $session['key'];
        /** @var string $uploadId */
        $uploadId = $session['upload_id'];
        /** @var list<string> $checksums */
        $checksums = $session['checksums'];
        /** @var string $transferMode */
        $transferMode = $session['transfer_mode'];

        if ($bytes > min($task->max_bytes, $globalMaxBytes, $this->storage->maxBytes())) {
            $this->bestEffortAbortAndDelete($session);

            return ['outcome' => 'payload_too_large'];
        }

        try {
            $completed = $this->storage->completeStaging($stagingKey, $uploadId, $bytes, $checksums);
        } catch (DomainException $error) {
            return ['outcome' => 'multipart_incomplete', 'error' => $error->getMessage()];
        }

        $staged = null;
        $committed = false;
        $deleteStaging = false;

        try {
            $prefixBytes = $this->resolvePrefixBytes($task);
            $prefix = $this->storage->readPrefix($completed, $prefixBytes);
            $detectedMime = $this->detectMime($prefix, is_string($session['content_type'] ?? null) ? $session['content_type'] : null);
            $validation = $this->validator->validate($task, $prefix, $detectedMime, $task->allow_html);
            if (! $validation->valid) {
                $deleteStaging = true;

                return ['outcome' => 'validation_failed', 'validation' => $validation];
            }

            $filename = is_string($session['filename'] ?? null) && $session['filename'] !== ''
                ? $session['filename']
                : ($task->expected_filename ?? 'artifact.bin');

            try {
                $staged = $this->storage->promoteStaged($task, $completed, $sha256, $bytes, $filename, $detectedMime);
            } catch (InvalidArgumentException $error) {
                if ($error->getMessage() === 'sha256_mismatch') {
                    $deleteStaging = true;

                    return [
                        'outcome' => 'validation_failed',
                        'validation' => PayloadValidationResult::rejected(
                            BrowseHubErrorCode::Sha256Mismatch->wireCode(),
                            'Uploaded payload SHA-256 mismatch.',
                            'sha256_mismatch',
                        ),
                    ];
                }

                throw $error;
            }

            // A replacement owner can still need the same multipart source. On a
            // failed guarded commit, clean up only this operation's promoted copy.
            $deleteStaging = $uploadOperationId === null;

            $persisted = $this->tasks->markUploaded(
                taskId: $taskId,
                workstationId: $workstationId,
                profileName: $profileName,
                leaseAttempt: $leaseAttempt,
                staged: $staged,
                transportTier: $transferMode,
                multipart: true,
                uploadOperationId: $uploadOperationId,
            );

            if ($persisted['outcome'] !== 'uploaded' || ! isset($persisted['artifact'])) {
                return ['outcome' => $persisted['outcome']];
            }

            $committed = true;
            $deleteStaging = true;
            $artifact = $persisted['artifact'];

            return [
                'outcome' => 'uploaded',
                'receipt' => [
                    'task_id' => $taskId,
                    'artifact_ref' => $artifact->artifactRef,
                    'size_bytes' => $artifact->sizeBytes,
                    'sha256' => $artifact->sha256,
                    'detected_extension' => $artifact->detectedExtension,
                ],
            ];
        } finally {
            if ($staged !== null && ! $committed) {
                $this->safeCleanupPromoted($staged);
            }
            if ($deleteStaging) {
                $this->safeDeleteStaging($completed);
            }
        }
    }

    /** @param array<string, mixed> $session */
    private function bestEffortAbortAndDelete(array $session): void
    {
        $key = $session['key'] ?? null;
        $uploadId = $session['upload_id'] ?? null;
        if (is_string($key) && $key !== '' && is_string($uploadId) && $uploadId !== '') {
            try {
                $this->storage->abort($key, $uploadId);
                $this->storage->deleteStaging($key);
            } catch (Throwable) {
                // Best-effort cleanup.
            }
        }
    }

    private function safeDeleteStaging(CompletedMultipart $completed): void
    {
        try {
            $this->storage->deleteStaging($completed->key);
        } catch (Throwable) {
            // S3 lifecycle handles residual staging keys.
        }
    }

    private function safeCleanupPromoted(StagedArtifact $staged): void
    {
        if ($this->artifactStorage !== null) {
            try {
                $this->artifactStorage->cleanupStaged($staged);
            } catch (Throwable) {
                // Best-effort cleanup of promoted artifact and host quota reservation.
            }
        }

        if (! ($this->artifactStorage instanceof MultipartArtifactStorage)) {
            try {
                $this->storage->deleteStaging($staged->stagingKey);
            } catch (Throwable) {
                // Best-effort cleanup when commit fails or lease was superseded.
            }
        }
    }

    private function resolvePrefixBytes(Task $task): int
    {
        $bytes = 8192;
        if ($this->challengeProfiles !== null && $task->challenge_profile_key !== null && $task->challenge_profile_key !== '') {
            $profile = $this->challengeProfiles->find($task->challenge_profile_key);
            if ($profile !== null) {
                $bytes = $profile->bodyPrefixBytes;
            }
        }

        return max(
            ChallengeProfileValidator::MIN_PREFIX_BYTES,
            min(ChallengeProfileValidator::MAX_PREFIX_BYTES, $bytes),
        );
    }

    private function detectMime(string $prefix, ?string $fallback): string
    {
        $detected = null;
        if (class_exists(finfo::class)) {
            $finfo = new finfo(FILEINFO_MIME_TYPE);
            $bufferMime = $finfo->buffer($prefix);
            if (is_string($bufferMime) && $bufferMime !== '') {
                $detected = $bufferMime;
            }
        }

        $mime = $detected ?? ($fallback !== null && $fallback !== '' ? $fallback : 'application/octet-stream');

        return $this->preserveCharsetForTextMime($mime, $fallback);
    }

    private function preserveCharsetForTextMime(string $mime, ?string $fallback): string
    {
        if ($fallback === null || $fallback === '' || str_contains($mime, ';')) {
            return $mime;
        }

        $base = strtolower(trim(explode(';', $mime, 2)[0]));
        $isTextual = str_starts_with($base, 'text/')
            || in_array($base, ['application/xml', 'application/rss+xml'], true);

        if (! $isTextual) {
            return $mime;
        }

        if (preg_match('/;\s*charset\s*=\s*"?([a-zA-Z0-9._-]+)"?/i', $fallback, $matches) === 1) {
            return sprintf('%s; charset=%s', $base, $matches[1]);
        }

        return $mime;
    }
}
