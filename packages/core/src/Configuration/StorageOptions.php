<?php

declare(strict_types=1);

namespace BrowseHub\Configuration;

use Packman\Attributes\Api;
use Packman\Config\Laravel\ConfigurationValidator;

/**
 * Compiled standalone artifact storage options.
 */
#[Api(since: '1.0')]
final readonly class StorageOptions
{
    /** @var list<string> */
    private const array KEYS = ['disk', 'prefix'];

    public function __construct(
        public string $disk = 'local',
        public string $prefix = 'browsehub-artifacts',
    ) {}

    /** @param array<array-key, mixed> $config */
    public static function fromArray(array $config, string $path = 'browsehub.storage'): self
    {
        $validator = new ConfigurationValidator;
        $validator->rejectUnknownKeys($config, self::KEYS, $path);

        $disk = $config['disk'] ?? 'local';
        if (! is_string($disk) || trim($disk) === '') {
            $validator->add($path.'.disk', 'must be a non-empty Flysystem disk name');
            $disk = 'local';
        }

        $prefix = $config['prefix'] ?? 'browsehub-artifacts';
        if (! is_string($prefix) || trim($prefix, '/') === '') {
            $validator->add($path.'.prefix', 'must be a non-empty storage path prefix');
            $prefix = 'browsehub-artifacts';
        } else {
            $prefix = trim($prefix, '/');
        }

        $validator->failIfAny();

        return new self(disk: $disk, prefix: $prefix);
    }
}
