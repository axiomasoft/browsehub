<?php

declare(strict_types=1);

namespace BrowseHub\Configuration;

use InvalidArgumentException;
use Override;
use Packman\Attributes\Api;
use Packman\Config\Contracts\OptionsFactory;
use Packman\Config\Data\TablePrefix;
use Packman\Config\Laravel\ConfigurationValidator;

/**
 * Immutable compiled root configuration snapshot for `axiomasoft/browsehub-core`.
 */
#[Api(since: '1.0')]
final readonly class BrowseHubOptions implements OptionsFactory
{
    /** @var list<string> */
    public const array ALLOWED_PROXY_MODES = ['direct', 'static', 'provider'];

    /** @var list<string> */
    private const array TOP_KEYS = [
        'connection',
        'schema',
        'table_prefix',
        'routes',
        'tasks',
        'storage',
        's3_multipart',
        'centrifugo',
        'proxy_mode',
        'static_proxy',
        'challenge_profiles',
        'locks',
    ];

    public function __construct(
        public ?string $connection = null,
        public ?string $schema = null,
        public TablePrefix $tablePrefix = new TablePrefix('bh_'),
        public RoutesOptions $routes = new RoutesOptions,
        public TasksOptions $tasks = new TasksOptions,
        public StorageOptions $storage = new StorageOptions,
        public MultipartOptions $s3Multipart = new MultipartOptions,
        public CentrifugoOptions $centrifugo = new CentrifugoOptions,
        public string $proxyMode = 'direct',
        public StaticProxyOptions $staticProxy = new StaticProxyOptions,
        public ChallengeProfilesOptions $challengeProfiles = new ChallengeProfilesOptions,
        public LocksOptions $locks = new LocksOptions,
    ) {}

    /** @param array<array-key, mixed> $config */
    #[Override]
    public static function fromArray(array $config, string $path = 'browsehub'): self
    {
        $validator = new ConfigurationValidator;
        $validator->rejectUnknownKeys($config, self::TOP_KEYS, $path);

        $connection = $config['connection'] ?? null;
        if ($connection !== null && (! is_string($connection) || trim($connection) === '')) {
            $validator->add($path.'.connection', 'must be null or a non-empty database connection name');
            $connection = null;
        }

        $schema = $config['schema'] ?? null;
        if ($schema !== null && (! is_string($schema) || preg_match('/^[a-z_][a-z0-9_]{0,62}$/D', $schema) !== 1)) {
            $validator->add($path.'.schema', 'must be null or a valid lowercase PostgreSQL schema identifier');
            $schema = null;
        }

        $tablePrefix = new TablePrefix('bh_');
        try {
            $tablePrefix = TablePrefix::fromArrayValue($config['table_prefix'] ?? 'bh_', $path.'.table_prefix');
        } catch (InvalidArgumentException $exception) {
            $validator->add($path.'.table_prefix', $exception->getMessage());
        }

        $proxyMode = $config['proxy_mode'] ?? 'direct';
        if (! is_string($proxyMode) || ! in_array($proxyMode, self::ALLOWED_PROXY_MODES, true)) {
            $validator->add($path.'.proxy_mode', 'must be one of: direct, static, provider');
            $proxyMode = 'direct';
        }

        $rawRoutes = self::requireSection($validator, $path.'.routes', $config['routes'] ?? []);
        $rawTasks = self::requireSection($validator, $path.'.tasks', $config['tasks'] ?? []);
        $rawStorage = self::requireSection($validator, $path.'.storage', $config['storage'] ?? []);
        $rawMultipart = self::requireSection($validator, $path.'.s3_multipart', $config['s3_multipart'] ?? []);
        $rawCentrifugo = self::requireSection($validator, $path.'.centrifugo', $config['centrifugo'] ?? []);
        $rawStaticProxy = self::requireSection($validator, $path.'.static_proxy', $config['static_proxy'] ?? []);
        $rawChallengeProfiles = self::requireSection($validator, $path.'.challenge_profiles', $config['challenge_profiles'] ?? []);
        $rawLocks = self::requireSection($validator, $path.'.locks', $config['locks'] ?? []);

        $validator->failIfAny();

        return new self(
            connection: $connection,
            schema: $schema,
            tablePrefix: $tablePrefix,
            routes: RoutesOptions::fromArray($rawRoutes, $path.'.routes'),
            tasks: TasksOptions::fromArray($rawTasks, $path.'.tasks'),
            storage: StorageOptions::fromArray($rawStorage, $path.'.storage'),
            s3Multipart: MultipartOptions::fromArray($rawMultipart, $path.'.s3_multipart'),
            centrifugo: CentrifugoOptions::fromArray($rawCentrifugo, $path.'.centrifugo'),
            proxyMode: $proxyMode,
            staticProxy: StaticProxyOptions::fromArray($rawStaticProxy, $path.'.static_proxy'),
            challengeProfiles: ChallengeProfilesOptions::fromArray($rawChallengeProfiles, $path.'.challenge_profiles'),
            locks: LocksOptions::fromArray($rawLocks, $path.'.locks'),
        );
    }

    /** @return array<array-key, mixed> */
    private static function requireSection(ConfigurationValidator $validator, string $path, mixed $value): array
    {
        if (! is_array($value)) {
            $validator->add($path, 'must be an array');

            return [];
        }

        return $value;
    }
}
