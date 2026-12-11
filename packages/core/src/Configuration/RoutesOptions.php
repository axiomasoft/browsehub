<?php

declare(strict_types=1);

namespace BrowseHub\Configuration;

use Packman\Attributes\Api;
use Packman\Config\Laravel\ConfigurationValidator;

/**
 * Compiled HTTP route prefix, middleware stack, and per-endpoint rate limits.
 */
#[Api(since: '1.0')]
final readonly class RoutesOptions
{
    /** @var list<string> */
    private const array KEYS = [
        'prefix',
        'middleware',
        'rate_limit_per_minute',
        'upload_rate_limit_per_minute',
        'centrifugo_rate_limit_per_minute',
    ];

    /**
     * @param  list<string>  $middleware
     */
    public function __construct(
        public string $prefix = 'api/browsehub/v1',
        public array $middleware = [],
        public int $rateLimitPerMinute = 240,
        public int $uploadRateLimitPerMinute = 120,
        public int $centrifugoRateLimitPerMinute = 2400,
    ) {}

    /** @param array<array-key, mixed> $config */
    public static function fromArray(array $config, string $path = 'browsehub.routes'): self
    {
        $validator = new ConfigurationValidator;
        $validator->rejectUnknownKeys($config, self::KEYS, $path);

        $prefix = $config['prefix'] ?? 'api/browsehub/v1';
        if (! is_string($prefix) || trim($prefix, '/') === '') {
            $validator->add($path.'.prefix', 'must be a non-empty route prefix');
            $prefix = 'api/browsehub/v1';
        } else {
            $prefix = trim($prefix, '/');
        }

        $middleware = [];
        $rawMiddleware = $config['middleware'] ?? [];
        if (! is_array($rawMiddleware) || ! array_is_list($rawMiddleware)) {
            $validator->add($path.'.middleware', 'must be a list of middleware names or class strings');
        } else {
            foreach ($rawMiddleware as $item) {
                if (! is_string($item) || trim($item) === '') {
                    $validator->add($path.'.middleware', 'entries must be non-empty strings');
                    break;
                }
                $middleware[] = $item;
            }
        }

        $rateLimit = self::positiveInt($validator, $config['rate_limit_per_minute'] ?? 240, $path.'.rate_limit_per_minute', 240);
        $uploadRateLimit = self::positiveInt($validator, $config['upload_rate_limit_per_minute'] ?? 120, $path.'.upload_rate_limit_per_minute', 120);
        $centrifugoRateLimit = self::positiveInt($validator, $config['centrifugo_rate_limit_per_minute'] ?? 2400, $path.'.centrifugo_rate_limit_per_minute', 2400);

        $validator->failIfAny();

        return new self(
            prefix: $prefix,
            middleware: $middleware,
            rateLimitPerMinute: $rateLimit,
            uploadRateLimitPerMinute: $uploadRateLimit,
            centrifugoRateLimitPerMinute: $centrifugoRateLimit,
        );
    }

    private static function positiveInt(ConfigurationValidator $validator, mixed $value, string $path, int $default): int
    {
        if (! is_int($value) || $value < 1) {
            $validator->add($path, 'must be an integer >= 1');

            return $default;
        }

        return $value;
    }
}
