<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Storage;

use BrowseHub\Configuration\StorageOptions;
use BrowseHub\Contracts\Challenges\ChallengeProfileProvider;
use BrowseHub\Contracts\Challenges\PayloadValidator;
use BrowseHub\Contracts\Storage\ArtifactStorage;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Domain\Dto\StoredArtifact;
use BrowseHub\Infrastructure\Challenges\ChallengeProfileValidator;
use BrowseHub\Infrastructure\Eloquent\Task;
use finfo;
use Illuminate\Contracts\Filesystem\Factory as FilesystemFactory;
use Illuminate\Support\Str;
use InvalidArgumentException;
use Override;
use Packman\Attributes\Api;
use RuntimeException;

/**
 * Standalone 2-phase Flysystem artifact storage verifying SHA-256 and leading prefix prior to commit.
 */
#[Api(since: '1.0')]
final readonly class FlysystemArtifactStorage implements ArtifactStorage
{
    private const int CHUNK_BYTES = 65536;

    public function __construct(
        private FilesystemFactory $filesystems,
        private StorageOptions $options,
        private PayloadValidator $validator,
        private ?ChallengeProfileProvider $challengeProfiles = null,
    ) {}

    #[Override]
    public function stageStream(
        Task $task,
        mixed $stream,
        int $expectedBytes,
        string $expectedSha256,
        ?string $filename,
        ?string $mime,
    ): StagedArtifact {
        if (! is_resource($stream)) {
            throw new InvalidArgumentException('stageStream requires a readable stream resource.');
        }

        $spool = tmpfile();
        if (! is_resource($spool)) {
            throw new RuntimeException('Unable to open temporary spool stream.');
        }

        try {
            $hashCtx = hash_init('sha256');
            $bytes = 0;
            $prefix = '';
            $prefixLimit = $this->resolvePrefixBytes($task);

            while (! feof($stream)) {
                $chunk = fread($stream, self::CHUNK_BYTES);
                if ($chunk === false) {
                    throw new RuntimeException('Failed reading upload stream.');
                }
                if ($chunk === '') {
                    continue;
                }
                $bytes += strlen($chunk);
                if ($bytes > $expectedBytes || $bytes > $task->max_bytes) {
                    throw new InvalidArgumentException('payload_too_large');
                }
                if (strlen($prefix) < $prefixLimit) {
                    $prefix .= substr($chunk, 0, $prefixLimit - strlen($prefix));
                }
                hash_update($hashCtx, $chunk);
                if (fwrite($spool, $chunk) === false) {
                    throw new RuntimeException('Failed writing temporary spool.');
                }
            }

            if ($bytes === 0) {
                throw new InvalidArgumentException('upstream_empty_body');
            }

            $actualSha256 = hash_final($hashCtx);
            if (! hash_equals(strtolower($expectedSha256), $actualSha256)) {
                throw new InvalidArgumentException('sha256_mismatch');
            }

            $detectedMime = $this->detectMime($prefix, $mime);
            $validation = $this->validator->validate($task, $prefix, $detectedMime, $task->allow_html);
            if (! $validation->valid) {
                throw new InvalidArgumentException($validation->errorCode ?? 'challenge_or_html_payload');
            }

            if (! rewind($spool)) {
                throw new RuntimeException('Failed rewinding temporary spool.');
            }

            $stagingKey = sprintf('%s/staging/%s/%s/%s', $this->options->prefix, $task->id, (string) Str::uuid(), $actualSha256);
            $disk = $this->filesystems->disk($this->options->disk);
            if (! $disk->writeStream($stagingKey, $spool)) {
                throw new RuntimeException('Failed writing staged artifact to Flysystem.');
            }

            return new StagedArtifact(
                stagingKey: $stagingKey,
                sha256: $actualSha256,
                sizeBytes: $bytes,
                filename: $filename ?? $task->expected_filename ?? 'artifact.bin',
                mime: $detectedMime,
                detectedExtension: $this->detectExtension($detectedMime, $filename),
            );
        } finally {
            fclose($spool);
        }
    }

    #[Override]
    public function commitLocked(Task $task, StagedArtifact $staged): StoredArtifact
    {
        $disk = $this->filesystems->disk($this->options->disk);
        $finalKey = sprintf('%s/committed/%s/%s', $this->options->prefix, $task->id, $staged->sha256);

        if ($staged->stagingKey !== $finalKey) {
            if ($disk->exists($finalKey)) {
                $disk->delete($staged->stagingKey);
            } elseif (! $disk->move($staged->stagingKey, $finalKey)) {
                throw new RuntimeException('Failed moving staged artifact to committed location.');
            }
        }

        return new StoredArtifact(
            artifactRef: $finalKey,
            filename: $staged->filename,
            mime: $staged->mime,
            sizeBytes: $staged->sizeBytes,
            sha256: $staged->sha256,
            detectedExtension: $staged->detectedExtension,
            metadata: $staged->metadata,
        );
    }

    #[Override]
    public function cleanupStaged(StagedArtifact $staged): void
    {
        $disk = $this->filesystems->disk($this->options->disk);
        if ($disk->exists($staged->stagingKey)) {
            $disk->delete($staged->stagingKey);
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
        if (class_exists(finfo::class)) {
            $finfo = new finfo(FILEINFO_MIME_TYPE);
            $detected = $finfo->buffer($prefix);
            if (is_string($detected) && $detected !== '') {
                return $detected;
            }
        }

        return $fallback !== null && $fallback !== '' ? $fallback : 'application/octet-stream';
    }

    private function detectExtension(string $mime, ?string $filename): ?string
    {
        if ($filename !== null && str_contains($filename, '.')) {
            $ext = strtolower(pathinfo($filename, PATHINFO_EXTENSION));
            if ($ext !== '') {
                return $ext;
            }
        }

        return match (strtolower(explode(';', $mime)[0])) {
            'application/pdf' => 'pdf',
            'text/csv' => 'csv',
            'text/html', 'application/xhtml+xml' => 'html',
            'application/xml', 'text/xml' => 'xml',
            'application/json' => 'json',
            'application/zip' => 'zip',
            default => null,
        };
    }
}
