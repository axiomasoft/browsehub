<?php

declare(strict_types=1);

namespace BrowseHub\Configuration;

use Packman\Attributes\Api;
use Packman\Config\Laravel\ConfigurationValidator;

/**
 * Compiled PostgreSQL lock timeouts and upload advisory-lock key prefix.
 */
#[Api(since: '1.0')]
final readonly class LocksOptions
{
    /** @var list<string> */
    private const array KEYS = ['lock_timeout', 'statement_timeout', 'upload_prefix', 'upload_lock_ttl_seconds'];

    public function __construct(
        public string $lockTimeout = '2s',
        public string $statementTimeout = '10s',
        public string $uploadPrefix = 'browsehub.task_upload:',
        public int $uploadLockTtlSeconds = 120,
    ) {}

    /** @param array<array-key, mixed> $config */
    public static function fromArray(array $config, string $path = 'browsehub.locks'): self
    {
        $validator = new ConfigurationValidator;
        $validator->rejectUnknownKeys($config, self::KEYS, $path);

        $lockTimeout = $config['lock_timeout'] ?? '2s';
        if (! is_string($lockTimeout) || preg_match('/^\d+(?:ms|s|min)$/', $lockTimeout) !== 1) {
            $validator->add($path.'.lock_timeout', 'must be a PostgreSQL duration literal such as 2s or 500ms');
            $lockTimeout = '2s';
        }

        $statementTimeout = $config['statement_timeout'] ?? '10s';
        if (! is_string($statementTimeout) || preg_match('/^\d+(?:ms|s|min)$/', $statementTimeout) !== 1) {
            $validator->add($path.'.statement_timeout', 'must be a PostgreSQL duration literal such as 10s or 5000ms');
            $statementTimeout = '10s';
        }

        $uploadPrefix = $config['upload_prefix'] ?? 'browsehub.task_upload:';
        if (! is_string($uploadPrefix) || trim($uploadPrefix) === '') {
            $validator->add($path.'.upload_prefix', 'must be a non-empty advisory lock key prefix');
            $uploadPrefix = 'browsehub.task_upload:';
        }

        $uploadLockTtlSeconds = $config['upload_lock_ttl_seconds'] ?? 120;
        if (! is_int($uploadLockTtlSeconds) || $uploadLockTtlSeconds < 5 || $uploadLockTtlSeconds > 3600) {
            $validator->add($path.'.upload_lock_ttl_seconds', 'must be an integer between 5 and 3600 seconds');
            $uploadLockTtlSeconds = 120;
        }

        $validator->failIfAny();

        return new self(
            lockTimeout: $lockTimeout,
            statementTimeout: $statementTimeout,
            uploadPrefix: $uploadPrefix,
            uploadLockTtlSeconds: $uploadLockTtlSeconds,
        );
    }
}
