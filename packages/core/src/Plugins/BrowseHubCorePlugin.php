<?php

declare(strict_types=1);

namespace BrowseHub\Plugins;

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Diagnostics\QueueInspector;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Application\Tasks\MultipartUploadService;
use BrowseHub\Application\Tasks\TaskQueueService;
use BrowseHub\Configuration\BrowseHubOptions;
use BrowseHub\Contracts\Authorization\Authorizer;
use BrowseHub\Contracts\Authorization\TenantContextResolver;
use BrowseHub\Contracts\Challenges\ChallengeProfileProvider;
use BrowseHub\Contracts\Challenges\PayloadValidator;
use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\Contracts\Proxy\RouteCatalogUiProvider;
use BrowseHub\Contracts\Routing\AllowedHostsResolver;
use BrowseHub\Contracts\Storage\ArtifactStorage;
use BrowseHub\Contracts\Storage\MultipartArtifactStorage;
use BrowseHub\Contracts\Tasks\TaskLeaseGate;
use BrowseHub\Contracts\Tasks\TaskLifecycleObserver;
use BrowseHub\Database\BrowseHubSchemaSets;
use BrowseHub\Database\PackageSchema;
use BrowseHub\Diagnostics\BrowseHubDoctorCheck;
use BrowseHub\Errors\BrowseHubProblemDefinitions;
use BrowseHub\Infrastructure\Challenges\ConfigChallengeProfileProvider;
use BrowseHub\Infrastructure\Challenges\DefaultHtmlGuardValidator;
use BrowseHub\Infrastructure\Proxy\DirectProxyProvider;
use BrowseHub\Infrastructure\Proxy\NullRouteCatalogUiProvider;
use BrowseHub\Infrastructure\Repositories\TaskRepository;
use BrowseHub\Infrastructure\Repositories\WorkstationRepository;
use BrowseHub\Infrastructure\Routing\SameOriginAllowedHostsResolver;
use BrowseHub\Infrastructure\Security\DefaultTenantContextResolver;
use BrowseHub\Infrastructure\Security\DenyAuthorizer;
use BrowseHub\Infrastructure\Storage\FlysystemArtifactStorage;
use BrowseHub\Infrastructure\Storage\S3MultipartArtifactStorage;
use BrowseHub\Panels\BrowseHubPanelProvider;
use Override;
use Packman\Attributes\Api;
use Packman\Config\Data\TablePrefix;
use Packman\Extensions\Concerns\Composition\ContributesToSlots;
use Packman\Extensions\Concerns\Composition\ProvidesCapabilities;
use Packman\Extensions\Concerns\Composition\ProvidesPanels;
use Packman\Extensions\Concerns\Configuration\Configurable;
use Packman\Extensions\Concerns\Persistence\OwnsSchema;
use Packman\Extensions\Concerns\Runtime\ProvidesDiagnostics;
use Packman\Extensions\Contracts\Composition\WithCapabilities;
use Packman\Extensions\Contracts\Composition\WithPanels;
use Packman\Extensions\Contracts\Composition\WithSlots;
use Packman\Extensions\Contracts\Configuration\WithConfiguration;
use Packman\Extensions\Contracts\Persistence\WithSchema;
use Packman\Extensions\Contracts\Runtime\WithDiagnostics;
use Packman\Plugins\Contracts\Registry\ExtensionPlugin;
use Packman\Plugins\Data\Plugin\PluginManifest;
use Packman\Plugins\Enums\Contributions\Cardinality;
use Packman\Plugins\Enums\Contributions\SlotKind;
use Packman\Plugins\Laravel\PluginRegistrar;

/**
 * Stateless Packman extension plugin composing BrowseHub's configuration, schema, capabilities, slots, panels, and diagnostics.
 */
#[Api(since: '1.0')]
final class BrowseHubCorePlugin implements ExtensionPlugin, WithCapabilities, WithConfiguration, WithDiagnostics, WithPanels, WithSchema, WithSlots
{
    use Configurable;
    use ContributesToSlots;
    use OwnsSchema;
    use ProvidesCapabilities;
    use ProvidesDiagnostics;
    use ProvidesPanels;

    public function __construct(private readonly TablePrefix $prefix = new TablePrefix('bh_')) {}

    #[Override]
    public function manifest(): PluginManifest
    {
        return new PluginManifest(
            id: 'axiomasoft.browsehub',
            version: '1.0.0',
            resourceRoot: dirname(__DIR__, 2),
            databases: ['pgsql'],
        );
    }

    #[Override]
    public function register(PluginRegistrar $registrar): void {}

    #[Override]
    public function configRoot(): string
    {
        return 'browsehub';
    }

    #[Override]
    public function defaultConfigPath(): string
    {
        return dirname(__DIR__, 2).'/config/browsehub.php';
    }

    /** @return class-string<BrowseHubOptions> */
    #[Override]
    public function optionsClass(): string
    {
        return BrowseHubOptions::class;
    }

    #[Override]
    public function tablePrefix(): string
    {
        return $this->prefix->value();
    }

    /** @return list<string> */
    #[Override]
    public function tableNouns(): array
    {
        return PackageSchema::TABLE_NOUNS;
    }

    #[Override]
    public function migrationPath(): string
    {
        return dirname(__DIR__, 2).'/database/migrations';
    }

    /** @return list<class-string> */
    #[Override]
    public function schemaSetProviders(): array
    {
        return [BrowseHubSchemaSets::class];
    }

    /** @return array<class-string, string> */
    #[Override]
    public function definedCapabilities(): array
    {
        return [
            Authorizer::class => Cardinality::OptionalSingle->value,
            TenantContextResolver::class => Cardinality::OptionalSingle->value,
            WorkstationRepository::class => Cardinality::RequiredSingle->value,
            TaskRepository::class => Cardinality::RequiredSingle->value,
            WorkstationSyncService::class => Cardinality::RequiredSingle->value,
            TaskQueueService::class => Cardinality::RequiredSingle->value,
            MultipartUploadService::class => Cardinality::RequiredSingle->value,
            ControlOutbox::class => Cardinality::RequiredSingle->value,
            QueueInspector::class => Cardinality::RequiredSingle->value,
            ChallengeProfileProvider::class => Cardinality::RequiredSingle->value,
            RouteCatalogUiProvider::class => Cardinality::RequiredSingle->value,
        ];
    }

    /** @return array<class-string, class-string> */
    #[Override]
    public function providedCapabilities(): array
    {
        return [
            Authorizer::class => DenyAuthorizer::class,
            TenantContextResolver::class => DefaultTenantContextResolver::class,
            WorkstationRepository::class => WorkstationRepository::class,
            TaskRepository::class => TaskRepository::class,
            WorkstationSyncService::class => WorkstationSyncService::class,
            TaskQueueService::class => TaskQueueService::class,
            MultipartUploadService::class => MultipartUploadService::class,
            ControlOutbox::class => ControlOutbox::class,
            QueueInspector::class => QueueInspector::class,
            ChallengeProfileProvider::class => ConfigChallengeProfileProvider::class,
            RouteCatalogUiProvider::class => NullRouteCatalogUiProvider::class,
        ];
    }

    /** @return array<class-string, array{kind: string, cardinality: string}> */
    #[Override]
    public function definedSlots(): array
    {
        return [
            ArtifactStorage::class => [
                'kind' => SlotKind::Handler->value,
                'cardinality' => Cardinality::Many->value,
            ],
            MultipartArtifactStorage::class => [
                'kind' => SlotKind::Handler->value,
                'cardinality' => Cardinality::Many->value,
            ],
            ProxyProvider::class => [
                'kind' => SlotKind::Handler->value,
                'cardinality' => Cardinality::Many->value,
            ],
            TaskLeaseGate::class => [
                'kind' => SlotKind::Guard->value,
                'cardinality' => Cardinality::OptionalSingle->value,
            ],
            TaskLifecycleObserver::class => [
                'kind' => SlotKind::EventSink->value,
                'cardinality' => Cardinality::OptionalSingle->value,
            ],
            AllowedHostsResolver::class => [
                'kind' => SlotKind::Contributor->value,
                'cardinality' => Cardinality::Many->value,
            ],
            PayloadValidator::class => [
                'kind' => SlotKind::Guard->value,
                'cardinality' => Cardinality::Many->value,
            ],
        ];
    }

    /** @return list<array{slot: class-string, id: string, implementation: class-string, priority?: int, key?: string|null}> */
    #[Override]
    public function slotContributions(): array
    {
        return [
            ['slot' => ArtifactStorage::class, 'id' => 'flysystem', 'key' => 'flysystem', 'implementation' => FlysystemArtifactStorage::class],
            ['slot' => MultipartArtifactStorage::class, 'id' => 's3_multipart', 'key' => 's3_multipart', 'implementation' => S3MultipartArtifactStorage::class],
            ['slot' => ProxyProvider::class, 'id' => 'direct', 'key' => 'direct', 'implementation' => DirectProxyProvider::class],
            ['slot' => AllowedHostsResolver::class, 'id' => 'same_origin', 'implementation' => SameOriginAllowedHostsResolver::class],
            ['slot' => PayloadValidator::class, 'id' => 'default_html_guard', 'implementation' => DefaultHtmlGuardValidator::class],
        ];
    }

    /** @return list<class-string> */
    #[Override]
    public function panelProviders(): array
    {
        return [BrowseHubPanelProvider::class];
    }

    /** @return list<class-string> */
    #[Override]
    public function healthChecks(): array
    {
        return [BrowseHubDoctorCheck::class];
    }

    /** @return list<class-string> */
    #[Override]
    public function problemProviders(): array
    {
        return [BrowseHubProblemDefinitions::class];
    }
}
