<?php

declare(strict_types=1);

namespace BrowseHub\ProxymaBridge;

use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Infrastructure\Repositories\WorkstationRepository;
use BrowseHub\ProxymaBridge\Contracts\CatalogAuthRunner;
use Illuminate\Contracts\Events\ShouldHandleEventsAfterCommit;
use Packman\Attributes\Api;
use Proxyma\Contracts\Catalog\CatalogQueries;
use Proxyma\Domain\Catalog\Events\EndpointCredentialsRotated;
use Proxyma\Domain\Catalog\Events\EndpointRetired;
use Proxyma\Domain\Catalog\Events\EndpointUpserted;
use Proxyma\Domain\Catalog\Events\RouteEnabledChanged;
use Proxyma\Domain\Catalog\Events\RouteProfileUpserted;
use Proxyma\Domain\Catalog\Events\RouteUpserted;
use Proxyma\Domain\Catalog\Route;
use Proxyma\Domain\Execution\Uuid;
use Proxyma\Domain\Policy\TenantKey;
use Psr\Log\LoggerInterface;
use Throwable;

/**
 * Synchronizes BrowseHub profile bindings and broadcasts control outbox notifications after Proxyma catalog commits.
 */
#[Api(since: '1.0')]
final readonly class SyncBrowserProfileOnCatalogMutation implements ShouldHandleEventsAfterCommit
{
    public function __construct(
        private CatalogAuthRunner $auth,
        private CatalogQueries $catalog,
        private WorkstationSyncService $workstationSync,
        private WorkstationRepository $workstations,
        private LoggerInterface $logger,
        private TenantKey $tenant = new TenantKey(TenantKey::SYSTEM),
    ) {}

    public function handleEndpointUpserted(EndpointUpserted $event): void
    {
        if ($event->wasCreated) {
            return;
        }

        $this->markEndpointRoutesPending($event->endpoint->id, 'pending_sync', 'endpoint_upserted');
    }

    public function handleEndpointCredentialsRotated(EndpointCredentialsRotated $event): void
    {
        $this->markEndpointRoutesPending($event->endpoint->id, 'pending_sync', 'endpoint_credentials_rotated');
    }

    public function handleEndpointRetired(EndpointRetired $event): void
    {
        $this->markEndpointRoutesPending($event->endpoint->id, 'pending_drain', 'endpoint_retired');
    }

    public function handleRouteUpserted(RouteUpserted $event): void
    {
        $status = $event->route->enabled ? 'pending_sync' : 'pending_drain';
        $this->workstationSync->recomputeGenerationsForRouteRefs([$event->route->id->value], $status, 'route_upserted');
    }

    public function handleRouteEnabledChanged(RouteEnabledChanged $event): void
    {
        $status = $event->route->enabled ? 'pending_sync' : 'pending_drain';
        $this->workstationSync->recomputeGenerationsForRouteRefs([$event->route->id->value], $status, 'route_enabled_changed');
    }

    public function handleRouteProfileUpserted(RouteProfileUpserted $event): void
    {
        $workstationIds = $this->workstations->enabledWorkstationIdsForPool($event->profile->profileKey);

        foreach ($workstationIds as $workstationId) {
            try {
                $this->workstationSync->reconcileBindingsForWorkstation($workstationId);
            } catch (Throwable $exception) {
                $this->logger->warning('Failed to reconcile BrowseHub workstation bindings on RouteProfileUpserted', [
                    'workstation_id' => $workstationId,
                    'profile_key' => $event->profile->profileKey,
                    'error' => $exception->getMessage(),
                ]);
            }
        }
    }

    private function markEndpointRoutesPending(Uuid $endpointId, string $applyStatus, string $reason): void
    {
        $routeRefs = $this->auth->runWithCatalogReadAccess(function () use ($endpointId): array {
            $routes = $this->catalog->routesForEndpoint($this->tenant, $endpointId);

            return array_map(
                static fn (Route $route): string => $route->id->value,
                $routes,
            );
        });

        $this->workstationSync->recomputeGenerationsForRouteRefs($routeRefs, $applyStatus, $reason);
    }
}
