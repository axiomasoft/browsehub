<?php

declare(strict_types=1);

namespace BrowseHub\Filament\Internal;

use BackedEnum;
use BrowseHub\Contracts\Authorization\Authorizer;
use BrowseHub\Filament\Resources\Workstations\WorkstationResource;
use BrowseHub\Filament\Widgets\WorkstationsOverviewWidget;
use Closure;
use Filament\Facades\Filament;
use Filament\Pages\Page;
use Filament\Panel;
use Filament\Resources\RelationManagers\RelationManager;
use Filament\Resources\Resource as FilamentResource;
use Filament\Widgets\Widget;
use Illuminate\Auth\Access\Response;
use Illuminate\Contracts\Auth\Access\Gate;
use Illuminate\Contracts\Container\Container;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Database\Eloquent\Model;
use Override;
use Packman\Attributes\Internal;
use Packman\Context\Contracts\ContextResolverInterface;
use Packman\Context\Data\ScopeRef;
use Packman\Context\Exceptions\ScopeUnavailableException;
use Packman\Filament\Contracts\FilamentPanelPlugin;
use Packman\Filament\Contracts\FilamentSurfaceGate;
use Packman\Filament\Enums\FilamentErrorCode;
use Packman\Panels\Contracts\Admission\PanelAdmitter;
use Packman\Panels\Contracts\Registry\PanelRegistry;
use Packman\Panels\Enums\Admission\TenantMode;
use Throwable;
use UnitEnum;

/**
 * Decorates Packman's {@see FilamentSurfaceGate} for BrowseHub workstation resources and widgets.
 */
#[Internal]
final readonly class BrowseHubSurfaceGate implements FilamentSurfaceGate
{
    public function __construct(
        private FilamentSurfaceGate $inner,
        private Gate $gate,
        private ?Container $container = null,
    ) {}

    /** @param class-string<FilamentResource> $resource */
    #[Override]
    public function authorizeResource(
        string $resource,
        string|UnitEnum $action,
        ?Model $record,
        FilamentPanelPlugin $plugin,
    ): Response {
        if ($resource !== WorkstationResource::class) {
            return $this->inner->authorizeResource($resource, $action, $record, $plugin);
        }

        if ($plugin->isEnforced() && ! in_array($resource, $plugin->getExclude()['resources'], true)) {
            $user = Filament::auth()->user();
            if ($user === null || ! $this->guardPanelAllows($plugin, $user)) {
                return Response::deny('Forbidden', FilamentErrorCode::AuthorizationDenied->value)->withStatus(403);
            }

            $hostGate = $this->inner->authorizeResource(
                $resource,
                $action,
                $record,
                self::unenforcedPluginProxy($plugin),
            );

            if (! $hostGate->allowed()) {
                return $hostGate;
            }

            return $this->domainResponse($action, $record);
        }

        $inner = $this->inner->authorizeResource($resource, $action, $record, $plugin);
        if (! $inner->allowed()) {
            return $inner;
        }

        return $this->domainResponse($action, $record);
    }

    /**
     * @param  class-string<RelationManager>  $relationManager
     * @param  (Closure(): Response)|null  $otherwise
     */
    #[Override]
    public function authorizeRelationManager(
        string $relationManager,
        string|UnitEnum $action,
        ?Model $record,
        FilamentPanelPlugin $plugin,
        ?Closure $otherwise = null,
    ): Response {
        return $this->inner->authorizeRelationManager($relationManager, $action, $record, $plugin, $otherwise);
    }

    /**
     * @param  class-string<Page>  $page
     * @param  (Closure(): Response)|null  $otherwise
     */
    #[Override]
    public function authorizePage(
        string $page,
        FilamentPanelPlugin $plugin,
        ?Closure $otherwise = null,
    ): Response {
        return $this->inner->authorizePage($page, $plugin, $otherwise);
    }

    /**
     * @param  class-string<Widget>  $widget
     * @param  (Closure(): Response)|null  $otherwise
     */
    #[Override]
    public function authorizeWidget(
        string $widget,
        FilamentPanelPlugin $plugin,
        ?Closure $otherwise = null,
    ): Response {
        if ($widget !== WorkstationsOverviewWidget::class) {
            return $this->inner->authorizeWidget($widget, $plugin, $otherwise);
        }

        if ($plugin->isEnforced() && ! in_array($widget, $plugin->getExclude()['widgets'], true)) {
            $user = Filament::auth()->user();
            if ($user === null || ! $this->guardPanelAllows($plugin, $user)) {
                return Response::deny('Forbidden', FilamentErrorCode::AuthorizationDenied->value)->withStatus(403);
            }
        }

        $inner = $this->inner->authorizeWidget($widget, $plugin, $otherwise);
        if (! $inner->allowed()) {
            return $inner;
        }

        return $this->domainResponse('viewAny', null);
    }

    /**
     * @template TModel of Model
     *
     * @param  class-string<FilamentResource>  $resource
     * @param  Builder<TModel>  $query
     * @return Builder<TModel>
     */
    #[Override]
    public function scopeVisibleQuery(
        string $resource,
        Builder $query,
        FilamentPanelPlugin $plugin,
    ): Builder {
        return $this->inner->scopeVisibleQuery($resource, $query, $plugin);
    }

    /** @param array<mixed> $arguments */
    #[Override]
    public function beforeGate(
        ?object $user,
        string $ability,
        array $arguments,
        FilamentPanelPlugin $plugin,
    ): ?bool {
        return $this->inner->beforeGate($user, $ability, $arguments, $plugin);
    }

    /** @param class-string $relationManager */
    #[Override]
    public function resolveRelationAbility(
        string $relationManager,
        FilamentPanelPlugin $plugin,
    ): ?string {
        return $this->inner->resolveRelationAbility($relationManager, $plugin);
    }

    #[Override]
    public function canExport(FilamentPanelPlugin $plugin): bool
    {
        return $this->inner->canExport($plugin);
    }

    private function domainResponse(string|UnitEnum $action, ?Model $record): Response
    {
        if ($this->container === null || ! $this->container->bound(Authorizer::class)) {
            return Response::allow();
        }

        $user = Filament::auth()->user();
        if ($user === null) {
            return Response::deny('Forbidden', FilamentErrorCode::AuthorizationDenied->value)->withStatus(403);
        }

        $actionName = $action instanceof BackedEnum
            ? (string) $action->value
            : ($action instanceof UnitEnum ? $action->name : $action);
        $ability = match ($actionName) {
            'create' => 'workstation.create',
            'update', 'edit', 'delete' => 'workstation.update',
            default => 'workstation.view',
        };

        $rawActorId = $user->getAuthIdentifier();
        $actorId = is_string($rawActorId) || is_int($rawActorId) ? (string) $rawActorId : 'user';
        $rawResourceId = $record?->getKey();
        $resourceId = is_string($rawResourceId) || is_int($rawResourceId) ? (string) $rawResourceId : null;

        try {
            $this->container->make(Authorizer::class)->authorize('user', $actorId, $ability, $resourceId);

            return Response::allow();
        } catch (Throwable) {
            return Response::deny('Forbidden', FilamentErrorCode::AuthorizationDenied->value)->withStatus(403);
        }
    }

    private function guardPanelAllows(FilamentPanelPlugin $plugin, object $user): bool
    {
        $guardPanelId = $plugin->getGuardPanel();
        if ($guardPanelId === null) {
            return true;
        }

        if ($this->container === null || ! $this->container->bound(PanelRegistry::class)) {
            return false;
        }

        $panels = $this->container->make(PanelRegistry::class);

        try {
            $panel = $panels->find($guardPanelId);
        } catch (Throwable) {
            return false;
        }

        if ($panel === null) {
            return false;
        }

        $entryPermission = $panel->entry();
        if ($entryPermission !== null) {
            $key = match (true) {
                is_string($entryPermission) => $entryPermission,
                $entryPermission instanceof BackedEnum => (string) $entryPermission->value,
                default => $entryPermission->name,
            };

            if (! $this->gate->has($key) || $this->gate->forUser($user)->denies($key)) {
                return false;
            }
        }

        $requiresAdmission = $panel->subjectModels() !== [] || $panel->tenantMode() === TenantMode::Required;
        if (! $requiresAdmission) {
            return true;
        }

        if (! $this->container->bound(PanelAdmitter::class)) {
            return false;
        }

        $scope = $this->resolveScope();
        if ($scope === null) {
            return false;
        }

        if ($panel->tenantMode() === TenantMode::Required && in_array($scope->id(), ['global', 'system', ''], true)) {
            return false;
        }

        return $this->container->make(PanelAdmitter::class)->admit($panel, $user, $scope) !== null;
    }

    private function resolveScope(): ?ScopeRef
    {
        if ($this->container === null || ! $this->container->bound(ContextResolverInterface::class)) {
            return new ScopeRef('global');
        }

        try {
            $resolved = $this->container->make(ContextResolverInterface::class)->current();
            if ($resolved === null) {
                return null;
            }

            return $resolved instanceof ScopeRef ? $resolved : new ScopeRef($resolved->id());
        } catch (ScopeUnavailableException) {
            return null;
        }
    }

    private static function unenforcedPluginProxy(FilamentPanelPlugin $plugin): FilamentPanelPlugin
    {
        return new readonly class($plugin) implements FilamentPanelPlugin
        {
            public function __construct(private FilamentPanelPlugin $inner) {}

            #[Override]
            public function getId(): string
            {
                return $this->inner->getId();
            }

            #[Override]
            public function register(Panel $panel): void
            {
                $this->inner->register($panel);
            }

            #[Override]
            public function boot(Panel $panel): void
            {
                $this->inner->boot($panel);
            }

            #[Override]
            public function getGuardPanel(): ?string
            {
                return $this->inner->getGuardPanel();
            }

            #[Override]
            public function isEnforced(): bool
            {
                return false;
            }

            /** @return array{resources: list<string>, pages: list<string>, widgets: list<string>} */
            #[Override]
            public function getExclude(): array
            {
                return $this->inner->getExclude();
            }

            /** @return list<string> */
            #[Override]
            public function getAbilities(): array
            {
                return $this->inner->getAbilities();
            }
        };
    }
}
