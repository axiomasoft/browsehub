<?php

declare(strict_types=1);

namespace BrowseHub\Configuration;

use Packman\Attributes\Api;
use Packman\Config\Laravel\ConfigurationValidator;

/**
 * Compiled S3 multipart upload staging options.
 */
#[Api(since: '1.0')]
final readonly class MultipartOptions
{
    /** @var list<string> */
    private const array KEYS = [
        'enabled',
        'upload_endpoint',
        'disk',
        'part_size_bytes',
        'max_bytes',
        'upload_ttl_seconds',
        'staging_prefix',
        'disk_config',
    ];

    /**
     * @param  array<string, mixed>|null  $diskConfig
     */
    public function __construct(
        public bool $enabled = false,
        public ?string $uploadEndpoint = null,
        public ?string $disk = null,
        public int $partSizeBytes = 8388608,
        public int $maxBytes = 268435456,
        public int $uploadTtlSeconds = 600,
        public string $stagingPrefix = 'staging',
        public ?array $diskConfig = null,
    ) {}

    /** @param array<array-key, mixed> $config */
    public static function fromArray(array $config, string $path = 'browsehub.s3_multipart'): self
    {
        $validator = new ConfigurationValidator;
        $validator->rejectUnknownKeys($config, self::KEYS, $path);

        $enabled = $config['enabled'] ?? false;
        if (! is_bool($enabled)) {
            $validator->add($path.'.enabled', 'must be a boolean');
            $enabled = false;
        }

        $uploadEndpoint = $config['upload_endpoint'] ?? null;
        if ($uploadEndpoint !== null && (! is_string($uploadEndpoint) || trim($uploadEndpoint) === '')) {
            $validator->add($path.'.upload_endpoint', 'must be null or a non-empty URL');
            $uploadEndpoint = null;
        }

        $disk = $config['disk'] ?? null;
        if ($disk !== null && (! is_string($disk) || trim($disk) === '')) {
            $validator->add($path.'.disk', 'must be null or a non-empty disk name');
            $disk = null;
        }

        $partSizeBytes = $config['part_size_bytes'] ?? 8388608;
        if (! is_int($partSizeBytes) || $partSizeBytes < 5242880) {
            $validator->add($path.'.part_size_bytes', 'must be an integer >= 5242880 (5 MiB)');
            $partSizeBytes = 8388608;
        }

        $maxBytes = $config['max_bytes'] ?? 268435456;
        if (! is_int($maxBytes) || $maxBytes < 1) {
            $validator->add($path.'.max_bytes', 'must be a positive integer');
            $maxBytes = 268435456;
        }

        $ttlSeconds = $config['upload_ttl_seconds'] ?? 600;
        if (! is_int($ttlSeconds) || $ttlSeconds < 60 || $ttlSeconds > 3600) {
            $validator->add($path.'.upload_ttl_seconds', 'must be an integer between 60 and 3600');
            $ttlSeconds = 600;
        }

        $stagingPrefix = $config['staging_prefix'] ?? 'staging';
        if (! is_string($stagingPrefix) || trim($stagingPrefix, '/') === '') {
            $validator->add($path.'.staging_prefix', 'must be a non-empty path prefix');
            $stagingPrefix = 'staging';
        } else {
            $stagingPrefix = trim($stagingPrefix, '/');
        }

        $diskConfig = null;
        if (array_key_exists('disk_config', $config) && $config['disk_config'] !== null) {
            if (! is_array($config['disk_config'])) {
                $validator->add($path.'.disk_config', 'must be null or an array');
            } else {
                /** @var array<string, mixed> $typedDiskConfig */
                $typedDiskConfig = $config['disk_config'];
                $diskConfig = $typedDiskConfig;
            }
        }

        $validator->failIfAny();

        return new self(
            enabled: $enabled,
            uploadEndpoint: $uploadEndpoint,
            disk: $disk,
            partSizeBytes: $partSizeBytes,
            maxBytes: $maxBytes,
            uploadTtlSeconds: $ttlSeconds,
            stagingPrefix: $stagingPrefix,
            diskConfig: $diskConfig,
        );
    }

    /** @return array<string, mixed> */
    public function __debugInfo(): array
    {
        return [
            'enabled' => $this->enabled,
            'uploadEndpoint' => $this->uploadEndpoint,
            'disk' => $this->disk,
            'partSizeBytes' => $this->partSizeBytes,
            'maxBytes' => $this->maxBytes,
            'uploadTtlSeconds' => $this->uploadTtlSeconds,
            'stagingPrefix' => $this->stagingPrefix,
            'diskConfig' => $this->diskConfig !== null ? self::redactDiskConfig($this->diskConfig) : null,
        ];
    }

    /**
     * @param  array<array-key, mixed>  $config
     * @return array<array-key, mixed>
     */
    private static function redactDiskConfig(array $config): array
    {
        $redacted = [];
        foreach ($config as $key => $value) {
            if (
                is_string($key)
                && in_array(
                    strtolower($key),
                    ['key', 'secret', 'token', 'password', 'access_key', 'access_key_id', 'secret_key', 'secret_access_key', 'session_token'],
                    true,
                )
            ) {
                $redacted[$key] = $value !== null && $value !== '' ? '[redacted]' : $value;
            } elseif (is_array($value)) {
                $redacted[$key] = self::redactDiskConfig($value);
            } else {
                $redacted[$key] = $value;
            }
        }

        return $redacted;
    }
}
