<?php

declare(strict_types=1);

namespace BrowseHub\Diagnostics;

use BrowseHub\Configuration\BrowseHubOptions;
use BrowseHub\Database\SchemaTables;
use Closure;
use Illuminate\Contracts\Config\Repository;
use Illuminate\Database\DatabaseManager;
use Override;
use Packman\Attributes\Api;
use Packman\Doctor\Contracts\DoctorCheck;
use Packman\Doctor\Data\DoctorContext;
use Packman\Doctor\Data\DoctorFinding;
use Throwable;

/**
 * Packman doctor check verifying `browsehub.same_connection`, `browsehub.centrifugo_partitions_match`,
 * `browsehub.proxy_provider_bound`, and PostgreSQL `bh_*` tables.
 */
#[Api(since: '1.0')]
final readonly class BrowseHubDoctorCheck implements DoctorCheck
{
    /**
     * @param  (Closure(): BrowseHubOptions)|null  $optionsResolver
     * @param  (Closure(): bool)|null  $proxyProviderBoundResolver
     */
    public function __construct(
        private ?Repository $config,
        private ?DatabaseManager $database = null,
        private ?BrowseHubOptions $options = null,
        private ?Closure $optionsResolver = null,
        private bool $externalProxyProviderBound = false,
        private ?int $expectedCentrifugoPartitions = null,
        private ?Closure $proxyProviderBoundResolver = null,
    ) {}

    #[Override]
    public function key(): string
    {
        return 'browsehub.runtime.configuration';
    }

    #[Override]
    public function title(): string
    {
        return 'BrowseHub connection alignment, Centrifugo partitions, proxy provider, and schema';
    }

    /** @return list<DoctorFinding> */
    #[Override]
    public function run(DoctorContext $context): array
    {
        $findings = [];
        $options = $this->resolveOptions($findings);
        if (! $options instanceof BrowseHubOptions) {
            return $findings;
        }

        if ($this->config !== null && $options->connection !== null) {
            $defaultConn = $this->config->get('database.default');
            if (is_string($defaultConn) && $defaultConn !== '' && $options->connection !== $defaultConn) {
                $findings[] = DoctorFinding::warning(
                    code: 'browsehub.same_connection',
                    message: sprintf(
                        'Configured browsehub.connection "%s" differs from default connection "%s"; observer locks require a single shared connection.',
                        $options->connection,
                        $defaultConn,
                    ),
                    remediation: 'Set browsehub.connection to null so BrowseHub shares the host default transaction connection.',
                );
            }
        }

        $expectedPartitions = $this->expectedCentrifugoPartitions ?? $options->centrifugo->expectedPartitions;
        if ($expectedPartitions !== null && $options->centrifugo->partitions !== $expectedPartitions) {
            $findings[] = DoctorFinding::error(
                code: 'browsehub.centrifugo_partitions_match',
                message: sprintf(
                    'BrowseHub centrifugo.partitions (%d) does not match expected Centrifugo consumer partitions (%d).',
                    $options->centrifugo->partitions,
                    $expectedPartitions,
                ),
                remediation: 'Align browsehub.centrifugo.partitions with consumers[].postgresql.num_partitions.',
            );
        }

        $proxyProviderBound = $this->proxyProviderBoundResolver !== null
            ? ($this->proxyProviderBoundResolver)()
            : $this->externalProxyProviderBound;

        if ($options->proxyMode === 'provider' && ! $proxyProviderBound) {
            $findings[] = DoctorFinding::warning(
                code: 'browsehub.proxy_provider_bound',
                message: 'browsehub.proxy_mode is "provider" but no external ProxyProvider bridge is bound.',
                remediation: 'Install and register axiomasoft/browsehub-proxyma-bridge or bind BrowseHub\\Contracts\\Proxy\\ProxyProvider.',
                evidence: ['proxy_provider_bound' => false],
            );
        }

        if ($this->database !== null) {
            try {
                $conn = $this->database->connection($options->connection);
                $missing = [];
                foreach (SchemaTables::tables($conn) as $table) {
                    if ($conn->getDriverName() === 'pgsql') {
                        $reg = $conn->selectOne('SELECT to_regclass(?) AS reg', [$table]);
                        if (! is_object($reg) || ! is_string($reg->reg ?? null)) {
                            $missing[] = $table;
                        }
                    } elseif (! $conn->getSchemaBuilder()->hasTable($table)) {
                        $missing[] = $table;
                    }
                }
                if ($missing !== []) {
                    $findings[] = DoctorFinding::error(
                        code: 'browsehub.doctor.schema_incomplete',
                        message: 'BrowseHub database tables are missing: '.implode(', ', $missing),
                        remediation: 'Load BrowseHubSchemaSets::migrationsPath() in your host ServiceProvider and run migrations.',
                    );
                }
            } catch (Throwable) {
                $findings[] = DoctorFinding::error(
                    code: 'browsehub.doctor.schema_unreachable',
                    message: 'Unable to verify BrowseHub database tables.',
                    remediation: 'Ensure the PostgreSQL connection is reachable and BrowseHub migrations have run.',
                );
            }
        }

        if ($findings === []) {
            $findings[] = DoctorFinding::ok(
                code: 'browsehub.doctor.healthy',
                message: 'BrowseHub options, connection alignment, partitions, and schema are healthy.',
                evidence: [
                    'table_prefix' => $options->tablePrefix->value(),
                    'proxy_mode' => $options->proxyMode,
                    'proxy_provider_bound' => $proxyProviderBound,
                ],
            );
        }

        return $findings;
    }

    /** @param list<DoctorFinding> $findings */
    private function resolveOptions(array &$findings): ?BrowseHubOptions
    {
        if ($this->options !== null) {
            return $this->options;
        }

        if ($this->optionsResolver !== null) {
            try {
                return ($this->optionsResolver)();
            } catch (Throwable $exception) {
                $findings[] = DoctorFinding::error(
                    code: 'browsehub.doctor.invalid_configuration',
                    message: 'Configured BrowseHub options failed validation: '.$exception->getMessage(),
                    remediation: 'Fix invalid entries under config/browsehub.php.',
                );

                return null;
            }
        }

        $findings[] = DoctorFinding::error(
            code: 'browsehub.doctor.options_unbound',
            message: 'BrowseHubOptions could not be resolved from the container.',
            remediation: 'Ensure BrowseHubServiceProvider is registered.',
        );

        return null;
    }
}
