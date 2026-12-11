<?php

declare(strict_types=1);

namespace BrowseHub\Configuration;

use Packman\Attributes\Api;
use Packman\Config\Data\SecretRef;
use Packman\Config\Laravel\ConfigurationValidator;

/**
 * Compiled Centrifugo control-plane push, namespace, partition, and proxy token options.
 */
#[Api(since: '1.0')]
final readonly class CentrifugoOptions
{
    /** @var list<string> */
    private const array KEYS = [
        'push_enabled',
        'proxy_token',
        'channel_namespaces',
        'outbox_channel',
        'partitions',
        'expected_partitions',
        'rpc_rate_limit_per_minute',
    ];

    /**
     * @param  list<string>  $channelNamespaces
     */
    public function __construct(
        public bool $pushEnabled = false,
        public SecretRef $proxyToken = new SecretRef(''),
        public array $channelNamespaces = ['browsehub'],
        public string $outboxChannel = 'browsehub_control_outbox',
        public int $partitions = 1,
        public ?int $expectedPartitions = null,
        public int $rpcRateLimitPerMinute = 240,
    ) {}

    /** @param array<array-key, mixed> $config */
    public static function fromArray(array $config, string $path = 'browsehub.centrifugo'): self
    {
        $validator = new ConfigurationValidator;
        $validator->rejectUnknownKeys($config, self::KEYS, $path);

        $pushEnabled = $config['push_enabled'] ?? false;
        if (! is_bool($pushEnabled)) {
            $validator->add($path.'.push_enabled', 'must be a boolean');
            $pushEnabled = false;
        }

        $rawToken = $config['proxy_token'] ?? '';
        if (! is_string($rawToken)) {
            $validator->add($path.'.proxy_token', 'must be a string');
            $rawToken = '';
        }

        $namespaces = [];
        $rawNamespaces = $config['channel_namespaces'] ?? ['browsehub'];
        if (! is_array($rawNamespaces) || ! array_is_list($rawNamespaces) || $rawNamespaces === []) {
            $validator->add($path.'.channel_namespaces', 'must be a non-empty list of channel namespace identifiers');
            $namespaces = ['browsehub'];
        } else {
            foreach ($rawNamespaces as $ns) {
                if (! is_string($ns) || preg_match('/^[a-z0-9_-]{1,32}$/', $ns) !== 1) {
                    $validator->add($path.'.channel_namespaces', 'entries must match ^[a-z0-9_-]{1,32}$');
                    $namespaces = ['browsehub'];
                    break;
                }
                $namespaces[] = $ns;
            }
        }

        $outboxChannel = $config['outbox_channel'] ?? 'browsehub_control_outbox';
        if (! is_string($outboxChannel) || preg_match('/^[a-z_][a-z0-9_]{0,62}$/', $outboxChannel) !== 1) {
            $validator->add($path.'.outbox_channel', 'must be a valid PostgreSQL notify channel identifier');
            $outboxChannel = 'browsehub_control_outbox';
        }

        $partitions = $config['partitions'] ?? 1;
        if (! is_int($partitions) || $partitions < 1 || $partitions > 1024) {
            $validator->add($path.'.partitions', 'must be an integer between 1 and 1024');
            $partitions = 1;
        }

        $rawExpectedPartitions = $config['expected_partitions'] ?? null;
        $expectedPartitions = null;
        if ($rawExpectedPartitions !== null) {
            if (is_int($rawExpectedPartitions)) {
                $expectedPartitions = $rawExpectedPartitions;
            } elseif (is_string($rawExpectedPartitions) && ctype_digit(trim($rawExpectedPartitions))) {
                $expectedPartitions = (int) trim($rawExpectedPartitions);
            } else {
                $validator->add($path.'.expected_partitions', 'must be null or an integer >= 1');
            }
            if ($expectedPartitions !== null && ($expectedPartitions < 1 || $expectedPartitions > 1024)) {
                $validator->add($path.'.expected_partitions', 'must be between 1 and 1024');
                $expectedPartitions = null;
            }
        }

        $rpcRateLimit = $config['rpc_rate_limit_per_minute'] ?? 240;
        if (! is_int($rpcRateLimit) || $rpcRateLimit < 1) {
            $validator->add($path.'.rpc_rate_limit_per_minute', 'must be an integer >= 1');
            $rpcRateLimit = 240;
        }

        $validator->failIfAny();

        return new self(
            pushEnabled: $pushEnabled,
            proxyToken: new SecretRef($rawToken),
            channelNamespaces: array_values(array_unique($namespaces)),
            outboxChannel: $outboxChannel,
            partitions: $partitions,
            expectedPartitions: $expectedPartitions,
            rpcRateLimitPerMinute: $rpcRateLimit,
        );
    }
}
