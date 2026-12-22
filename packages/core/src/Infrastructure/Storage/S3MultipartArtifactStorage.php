<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Storage;

use Aws\Exception\AwsException;
use Aws\ResultInterface;
use Aws\Signature\S3SignatureV4;
use BrowseHub\Configuration\MultipartOptions;
use BrowseHub\Contracts\Storage\MultipartArtifactStorage;
use BrowseHub\Domain\Dto\CompletedMultipart;
use BrowseHub\Domain\Dto\StagedArtifact;
use BrowseHub\Infrastructure\Eloquent\Task;
use DomainException;
use Illuminate\Contracts\Filesystem\Factory as FilesystemFactory;
use Illuminate\Filesystem\AwsS3V3Adapter;
use Illuminate\Filesystem\FilesystemManager;
use Illuminate\Support\Str;
use InvalidArgumentException;
use Override;
use Packman\Attributes\Api;
use Psr\Http\Message\StreamInterface;
use RuntimeException;

/**
 * Two-phase S3 multipart artifact storage using compiled {@see MultipartOptions} (zero ambient `config()`).
 */
#[Api(since: '1.0')]
final readonly class S3MultipartArtifactStorage implements MultipartArtifactStorage
{
    // Stays within PHP's 2 MiB php://temp in-memory threshold to avoid spilling large objects to disk.
    private const int DIGEST_CHUNK_BYTES = 2 * 1024 * 1024;

    public function __construct(
        private FilesystemFactory $filesystems,
        private MultipartOptions $options,
        private bool $allowHttpEndpoint = false,
    ) {}

    #[Override]
    public function isEnabled(): bool
    {
        $endpoint = $this->options->uploadEndpoint;
        if (! $this->options->enabled || $endpoint === null || $endpoint === '' || $this->options->disk === null) {
            return false;
        }

        $url = parse_url($endpoint);
        if (! is_array($url) || ! isset($url['host']) || isset($url['user']) || isset($url['pass']) || isset($url['query']) || isset($url['fragment'])) {
            return false;
        }

        $scheme = $url['scheme'] ?? null;

        return $scheme === 'https' || ($this->allowHttpEndpoint && $scheme === 'http');
    }

    #[Override]
    public function partSizeBytes(): int
    {
        return $this->options->partSizeBytes;
    }

    #[Override]
    public function maxBytes(): int
    {
        return $this->options->maxBytes;
    }

    #[Override]
    public function uploadTtlSeconds(): int
    {
        return $this->options->uploadTtlSeconds;
    }

    public function partCount(int $bytes): int
    {
        $partSize = $this->options->partSizeBytes;

        return intdiv($bytes + $partSize - 1, $partSize);
    }

    #[Override]
    public function start(string $stagingKey): string
    {
        $adapter = $this->adapter();
        $result = $this->execute($adapter, 'CreateMultipartUpload', $stagingKey, [
            'ContentType' => 'application/octet-stream',
            'ChecksumAlgorithm' => 'SHA256',
        ]);
        $uploadId = $result->get('UploadId');
        if (! is_string($uploadId) || $uploadId === '') {
            throw new RuntimeException('Object storage omitted the multipart upload ID.');
        }

        return $uploadId;
    }

    /**
     * @param  list<string>  $checksums
     * @return list<array{number: int, bytes: int, url: string, headers: array<string, string>}>
     */
    #[Override]
    public function signedParts(string $stagingKey, string $uploadId, int $bytes, array $checksums, int $expiresAt): array
    {
        $signer = $this->signerAdapter();
        $client = $signer->getClient();
        $bucket = $this->bucket($signer);
        $parts = [];
        $partSize = $this->options->partSizeBytes;

        foreach ($checksums as $index => $checksum) {
            $number = $index + 1;
            $size = min($partSize, $bytes - $index * $partSize);
            $command = $client->getCommand('UploadPart', [
                'Bucket' => $bucket,
                'Key' => $signer->path($stagingKey),
                'UploadId' => $uploadId,
                'PartNumber' => $number,
                'ContentLength' => $size,
                'ChecksumSHA256' => $checksum,
            ]);
            $signed = $client->createPresignedRequest($command, $expiresAt);
            parse_str($signed->getUri()->getQuery(), $query);
            $query = array_change_key_case($query, CASE_LOWER);
            $signedHeaders = $query['x-amz-signedheaders'] ?? null;
            $headers = is_string($signedHeaders) ? explode(';', $signedHeaders) : [];
            $headerVal = $signed->getHeaderLine('x-amz-content-sha256');
            $payloadMode = $headerVal !== '' ? $headerVal : ($query['x-amz-content-sha256'] ?? null);
            if (! in_array('content-length', $headers, true) || ! in_array('x-amz-checksum-sha256', $headers, true) || $payloadMode !== 'UNSIGNED-PAYLOAD') {
                throw new RuntimeException('S3 did not bind the size and SHA-256 to the signed part.');
            }
            $parts[] = [
                'number' => $number,
                'bytes' => $size,
                'url' => (string) $signed->getUri(),
                'headers' => [
                    'content-length' => (string) $size,
                    'x-amz-checksum-sha256' => $checksum,
                    'x-amz-content-sha256' => $payloadMode,
                ],
            ];
        }

        return $parts;
    }

    /**
     * @param  list<string>  $checksums
     */
    #[Override]
    public function completeStaging(string $stagingKey, string $uploadId, int $bytes, array $checksums): CompletedMultipart
    {
        $adapter = $this->adapter();
        try {
            $head = $this->execute($adapter, 'HeadObject', $stagingKey);
        } catch (AwsException $error) {
            if ($error->getStatusCode() !== 404) {
                throw $error;
            }
            $list = $this->execute($adapter, 'ListParts', $stagingKey, [
                'UploadId' => $uploadId,
                'MaxParts' => max(64, count($checksums)),
            ]);
            $uploaded = $list->get('Parts');
            if ($list->get('IsTruncated') === true || ! is_array($uploaded) || count($uploaded) !== count($checksums)) {
                throw new DomainException('Multipart upload is incomplete.');
            }

            $parts = [];
            $partSize = $this->options->partSizeBytes;
            foreach ($checksums as $index => $checksum) {
                $size = min($partSize, $bytes - $index * $partSize);
                $part = $uploaded[$index] ?? [];
                if (
                    ! is_array($part)
                    || filter_var($part['PartNumber'] ?? null, FILTER_VALIDATE_INT) !== $index + 1
                    || filter_var($part['Size'] ?? null, FILTER_VALIDATE_INT) !== $size
                    || ! is_string($part['ETag'] ?? null)
                ) {
                    throw new DomainException('Multipart upload part number, size or ETag is invalid.');
                }
                if (($part['ChecksumSHA256'] ?? null) !== $checksum) {
                    throw new DomainException('Multipart upload part checksum is invalid.');
                }
                $parts[] = ['PartNumber' => $index + 1, 'ETag' => $part['ETag'], 'ChecksumSHA256' => $checksum];
            }
            $this->execute($adapter, 'CompleteMultipartUpload', $stagingKey, [
                'UploadId' => $uploadId,
                'MultipartUpload' => ['Parts' => $parts],
                'MpuObjectSize' => $bytes,
            ]);
            $head = $this->execute($adapter, 'HeadObject', $stagingKey);
        }

        $etag = $head->get('ETag');
        if (filter_var($head->get('ContentLength'), FILTER_VALIDATE_INT) !== $bytes || ! is_string($etag) || $etag === '') {
            throw new DomainException('Multipart object size is invalid.');
        }

        return new CompletedMultipart(
            disk: $this->options->disk ?? 's3',
            key: $stagingKey,
            uploadId: $uploadId,
            etag: $etag,
            sizeBytes: $bytes,
            sha256: '',
            checksums: $checksums,
        );
    }

    #[Override]
    public function readPrefix(CompletedMultipart $completed, int $bytes = 8192): string
    {
        $endByte = max(0, $bytes - 1);
        $result = $this->execute($this->adapter(), 'GetObject', $completed->key, [
            'Range' => "bytes=0-{$endByte}",
            'IfMatch' => $completed->etag,
        ]);
        $body = $result->get('Body');
        if (! $body instanceof StreamInterface) {
            throw new RuntimeException('Object storage omitted the multipart content.');
        }

        try {
            $buffer = '';
            while (! $body->eof() && strlen($buffer) < $bytes) {
                $chunk = $body->read($bytes - strlen($buffer));
                if ($chunk === '') {
                    break;
                }
                $buffer .= $chunk;
            }

            return $buffer;
        } finally {
            $body->close();
        }
    }

    #[Override]
    public function promoteStaged(
        Task $task,
        CompletedMultipart $completed,
        string $sha256,
        int $bytes,
        string $filename,
        string $mime,
        ?string $detectedExtension = null,
    ): StagedArtifact {
        $adapter = $this->adapter();
        $this->verifyStagedDigest($adapter, $completed, $sha256, $bytes);

        $bucket = $this->bucket($adapter);
        $targetKey = sprintf('%s/committed/%s/%s/%s', $this->options->stagingPrefix, $task->id, (string) Str::uuid(), $sha256);
        $source = implode('/', array_map(rawurlencode(...), explode('/', $bucket.'/'.$adapter->path($completed->key))));

        $this->execute($adapter, 'CopyObject', $targetKey, [
            'CopySource' => $source,
            'CopySourceIfMatch' => $completed->etag,
        ]);

        return new StagedArtifact(
            stagingKey: $targetKey,
            sha256: $sha256,
            sizeBytes: $bytes,
            filename: $filename,
            mime: $mime,
            detectedExtension: $detectedExtension,
            metadata: ['etag' => $completed->etag, 'source_key' => $completed->key],
        );
    }

    private function verifyStagedDigest(
        AwsS3V3Adapter $adapter,
        CompletedMultipart $completed,
        string $expectedSha256,
        int $expectedBytes,
    ): void {
        if ($expectedBytes < 1 || $completed->sizeBytes !== $expectedBytes) {
            throw new InvalidArgumentException('sha256_mismatch');
        }

        $hashCtx = hash_init('sha256');
        $offset = 0;

        while ($offset < $expectedBytes) {
            $chunkLimit = min(self::DIGEST_CHUNK_BYTES, $expectedBytes - $offset);
            $endByte = $offset + $chunkLimit - 1;

            $result = $this->execute($adapter, 'GetObject', $completed->key, [
                'Range' => "bytes={$offset}-{$endByte}",
                'IfMatch' => $completed->etag,
            ]);

            $contentRange = $result->get('ContentRange');
            if (is_string($contentRange) && preg_match('#^bytes\s+(\d+)-(\d+)/(\d+)$#', $contentRange, $matches) === 1) {
                if ((int) $matches[1] !== $offset || (int) $matches[2] !== $endByte || (int) $matches[3] !== $expectedBytes) {
                    throw new InvalidArgumentException('sha256_mismatch');
                }
            }

            $body = $result->get('Body');
            if (! $body instanceof StreamInterface) {
                throw new RuntimeException('Object storage omitted the multipart content.');
            }

            $chunkBytes = 0;
            try {
                while (! $body->eof() && $chunkBytes < $chunkLimit) {
                    $chunk = $body->read(min(65536, $chunkLimit - $chunkBytes));
                    if ($chunk === '') {
                        break;
                    }
                    $chunkBytes += strlen($chunk);
                    hash_update($hashCtx, $chunk);
                }

                if ($chunkBytes !== $chunkLimit) {
                    throw new RuntimeException('Unexpected EOF while verifying multipart object digest.');
                }

                if (! $body->eof() && $body->read(1) !== '') {
                    throw new RuntimeException('Object storage ignored bounded Range while verifying multipart digest.');
                }
            } finally {
                $body->close();
            }

            $offset += $chunkBytes;
        }

        $actualSha256 = hash_final($hashCtx);
        if (! hash_equals(strtolower($expectedSha256), $actualSha256)) {
            throw new InvalidArgumentException('sha256_mismatch');
        }
    }

    #[Override]
    public function abort(string $stagingKey, string $uploadId): void
    {
        try {
            $this->execute($this->adapter(), 'AbortMultipartUpload', $stagingKey, ['UploadId' => $uploadId]);
        } catch (AwsException $error) {
            if ($error->getStatusCode() !== 404) {
                throw $error;
            }
        }
    }

    #[Override]
    public function deleteStaging(string $stagingKey): void
    {
        $this->execute($this->adapter(), 'DeleteObject', $stagingKey);
    }

    /**
     * @param  array<string, mixed>  $options
     * @return ResultInterface<mixed>
     */
    private function execute(AwsS3V3Adapter $adapter, string $operation, string $key, array $options = []): ResultInterface
    {
        $client = $adapter->getClient();

        return $client->execute($client->getCommand($operation, [
            ...$options,
            'Bucket' => $this->bucket($adapter),
            'Key' => $adapter->path($key),
        ]));
    }

    private function bucket(AwsS3V3Adapter $adapter): string
    {
        $bucket = $adapter->getConfig()['bucket'] ?? null;
        if (! is_string($bucket) || $bucket === '') {
            throw new RuntimeException('S3 disk configuration must define a non-empty bucket.');
        }

        return $bucket;
    }

    private function adapter(): AwsS3V3Adapter
    {
        if ($this->options->disk === null) {
            throw new RuntimeException('Multipart storage disk is not configured.');
        }

        $adapter = $this->filesystems->disk($this->options->disk);
        if (! $adapter instanceof AwsS3V3Adapter) {
            throw new RuntimeException('Direct multipart upload requires an S3 adapter.');
        }

        return $adapter;
    }

    private function signerAdapter(): AwsS3V3Adapter
    {
        if ($this->options->diskConfig === null) {
            return $this->adapter();
        }

        if (! $this->filesystems instanceof FilesystemManager) {
            throw new RuntimeException('Direct multipart signing requires FilesystemManager.');
        }

        $signer = $this->filesystems->createS3Driver([
            ...$this->options->diskConfig,
            'endpoint' => $this->options->uploadEndpoint,
            'signature_version' => 's3v4',
            'signature_provider' => static fn (string $_version, string $service, string $region): S3SignatureV4 => new class($service, $region) extends S3SignatureV4
            {
                /** @return array<string, bool> */
                protected function getHeaderBlacklist(): array
                {
                    /** @var array<string, bool> $headers */
                    $headers = parent::getHeaderBlacklist();
                    unset($headers['content-length']);

                    return $headers;
                }
            },
        ]);

        if (! $signer instanceof AwsS3V3Adapter) {
            throw new RuntimeException('Direct multipart upload requires an S3 adapter.');
        }

        return $signer;
    }
}
