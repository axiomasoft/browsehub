<?php

declare(strict_types=1);

namespace BrowseHub\Configuration;

use Packman\Attributes\Api;
use Packman\Config\Laravel\ConfigurationValidator;

/**
 * Compiled task leasing, retry, size ceiling, and target SSRF/redirect options.
 */
#[Api(since: '1.0')]
final readonly class TasksOptions
{
    /** Upper bound for the configured default and for a task's context_payload.max_attempts. */
    public const int MAX_ATTEMPTS_CEILING = 10;

    /** @var list<string> */
    private const array KEYS = [
        'default_lease_seconds',
        'max_lease_seconds',
        'lease_grace_seconds',
        'max_attempts',
        'claim_retries',
        'default_max_bytes',
        'allow_private_targets',
        'allowed_hosts',
    ];

    /**
     * @param  list<string>  $allowedHosts
     */
    public function __construct(
        public int $defaultLeaseSeconds = 180,
        public int $maxLeaseSeconds = 600,
        public int $leaseGraceSeconds = 30,
        public int $maxAttempts = 3,
        public int $claimRetries = 3,
        public int $defaultMaxBytes = 268435456,
        public bool $allowPrivateTargets = false,
        public array $allowedHosts = [],
    ) {}

    /** @param array<array-key, mixed> $config */
    public static function fromArray(array $config, string $path = 'browsehub.tasks'): self
    {
        $validator = new ConfigurationValidator;
        $validator->rejectUnknownKeys($config, self::KEYS, $path);

        $defaultLease = $config['default_lease_seconds'] ?? 180;
        if (! is_int($defaultLease) || $defaultLease < 60 || $defaultLease > 3600) {
            $validator->add($path.'.default_lease_seconds', 'must be an integer between 60 and 3600');
            $defaultLease = 180;
        }

        $maxLease = $config['max_lease_seconds'] ?? 600;
        if (! is_int($maxLease) || $maxLease < 60 || $maxLease > 3600) {
            $validator->add($path.'.max_lease_seconds', 'must be an integer between 60 and 3600');
            $maxLease = 600;
        }

        if ($defaultLease > $maxLease) {
            $validator->add($path.'.default_lease_seconds', 'must not exceed max_lease_seconds');
        }

        $leaseGrace = $config['lease_grace_seconds'] ?? 30;
        if (! is_int($leaseGrace) || $leaseGrace < 0 || $leaseGrace > 600) {
            $validator->add($path.'.lease_grace_seconds', 'must be an integer between 0 and 600');
            $leaseGrace = 30;
        }

        $maxAttempts = $config['max_attempts'] ?? 3;
        if (! is_int($maxAttempts) || $maxAttempts < 1 || $maxAttempts > self::MAX_ATTEMPTS_CEILING) {
            $validator->add($path.'.max_attempts', 'must be an integer between 1 and '.self::MAX_ATTEMPTS_CEILING);
            $maxAttempts = 3;
        }

        $claimRetries = $config['claim_retries'] ?? 3;
        if (! is_int($claimRetries) || $claimRetries < 1 || $claimRetries > 10) {
            $validator->add($path.'.claim_retries', 'must be an integer between 1 and 10');
            $claimRetries = 3;
        }

        $defaultMaxBytes = $config['default_max_bytes'] ?? 268435456;
        if (! is_int($defaultMaxBytes) || $defaultMaxBytes < 1) {
            $validator->add($path.'.default_max_bytes', 'must be a positive integer');
            $defaultMaxBytes = 268435456;
        }

        $allowPrivate = $config['allow_private_targets'] ?? false;
        if (! is_bool($allowPrivate)) {
            $validator->add($path.'.allow_private_targets', 'must be a boolean');
            $allowPrivate = false;
        }

        $allowedHosts = [];
        $rawHosts = $config['allowed_hosts'] ?? [];
        if (! is_array($rawHosts) || ! array_is_list($rawHosts)) {
            $validator->add($path.'.allowed_hosts', 'must be a list of lowercase hostnames');
        } else {
            foreach ($rawHosts as $host) {
                if (! is_string($host) || trim($host) === '' || str_contains($host, '*')) {
                    $validator->add($path.'.allowed_hosts', 'must contain exact non-wildcard hostnames');
                    break;
                }
                $allowedHosts[] = strtolower(trim($host));
            }
        }

        $validator->failIfAny();

        return new self(
            defaultLeaseSeconds: $defaultLease,
            maxLeaseSeconds: $maxLease,
            leaseGraceSeconds: $leaseGrace,
            maxAttempts: $maxAttempts,
            claimRetries: $claimRetries,
            defaultMaxBytes: $defaultMaxBytes,
            allowPrivateTargets: $allowPrivate,
            allowedHosts: array_values(array_unique($allowedHosts)),
        );
    }
}
