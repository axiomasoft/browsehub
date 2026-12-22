<?php

declare(strict_types=1);

namespace BrowseHub\Laravel\Console;

use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Contracts\Proxy\RouteCatalogUiProvider;
use BrowseHub\Domain\Enums\DriverKind;
use BrowseHub\Infrastructure\Repositories\WorkstationRepository;
use DomainException;
use Illuminate\Console\Command;
use Illuminate\Support\Str;
use InvalidArgumentException;
use JsonException;
use Override;
use Packman\Attributes\Api;
use Symfony\Component\Console\Attribute\AsCommand;

/**
 * Artisan CLI for registering and managing BrowseHub workstations and bindings without touching Proxyma internals.
 */
#[Api(since: '1.0')]
#[AsCommand(name: 'browsehub:workstation')]
final class BrowseHubWorkstationCommand extends Command
{
    #[Override]
    protected $signature = 'browsehub:workstation
        {action : register|bind|unbind|status|disable|enable|rotate-token|start-profiles|stop-profiles|release-profiles|set-driver|reconcile}
        {--name= : Workstation name (for register)}
        {--route-pool= : Route pool key for dynamic auto-sync (for register)}
        {--workstation= : Workstation UUID}
        {--profile= : Local browser profile name}
        {--namespace=default : Namespace for this binding (for bind)}
        {--metadata= : Optional JSON object with custom profile metadata (for bind)}
        {--driver= : Browser driver kind: yandex_mv3|chromium_cdp (for bind/set-driver)}
        {--route= : Route reference (for bind)}';

    #[Override]
    protected $description = 'Manage BrowseHub workstation registrations, profile bindings, and sync status.';

    public function handle(WorkstationSyncService $sync, RouteCatalogUiProvider $catalog): int
    {
        $action = $this->input->getArgument('action');
        if (! is_string($action)) {
            return $this->failWith('A workstation action is required.', self::INVALID);
        }

        try {
            return match ($action) {
                'register' => $this->handleRegister($sync, $catalog),
                'bind' => $this->handleBind($sync),
                'unbind' => $this->handleUnbind($sync),
                'status' => $this->handleStatus($sync),
                'disable' => $this->handleDisable($sync),
                'enable' => $this->handleEnable($sync),
                'rotate-token' => $this->handleRotateToken($sync),
                'start-profiles' => $this->handleDesiredRunning($sync, true, 'start-profiles'),
                'stop-profiles' => $this->handleDesiredRunning($sync, false, 'stop-profiles'),
                'release-profiles' => $this->handleDesiredRunning($sync, null, 'release-profiles'),
                'set-driver' => $this->handleSetDriver($sync),
                'reconcile' => $this->handleReconcile($sync),
                default => $this->failWith("Unsupported action: {$action}.", self::INVALID),
            };
        } catch (InvalidArgumentException|JsonException $exception) {
            return $this->failWith($exception->getMessage(), self::INVALID);
        } catch (DomainException $exception) {
            return $this->failWith($exception->getMessage(), self::FAILURE);
        }
    }

    private function handleRegister(WorkstationSyncService $sync, RouteCatalogUiProvider $catalog): int
    {
        $name = $this->trimmedOption('name');
        if ($name === '') {
            return $this->failWith('--name is required for register.', self::INVALID);
        }

        $routePool = $this->option('route-pool');
        $poolKey = is_string($routePool) && trim($routePool) !== '' ? trim($routePool) : null;
        if ($poolKey !== null) {
            $pools = $catalog->listActivePools();
            if (! array_key_exists($poolKey, $pools)) {
                $this->getOutput()->getErrorStyle()->warning("Route pool '{$poolKey}' was not found in active pools; workstation will have 0 auto-managed profiles until it exists.");
            }
        }

        $created = $sync->registerWorkstation($name, $poolKey);
        $this->line(json_encode($created, JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }

    private function handleBind(WorkstationSyncService $sync): int
    {
        $workstation = $this->requireWorkstationUuid('bind');
        $profile = $this->trimmedOption('profile');
        $route = $this->trimmedOption('route');
        if ($workstation === null || $profile === '' || $route === '') {
            return $this->failWith('--workstation, --profile and --route are required for bind.', self::INVALID);
        }

        $nsOption = $this->option('namespace');
        $namespace = is_string($nsOption) && trim($nsOption) !== '' ? trim($nsOption) : WorkstationSyncService::DEFAULT_NAMESPACE;

        $rawMeta = $this->option('metadata');
        $decodedMeta = is_string($rawMeta) && $rawMeta !== ''
            ? json_decode($rawMeta, true, 16, JSON_THROW_ON_ERROR)
            : null;
        if ($decodedMeta !== null && (! is_array($decodedMeta) || ($decodedMeta !== [] && array_is_list($decodedMeta)))) {
            return $this->failWith('--metadata must be a JSON object.', self::INVALID);
        }

        /** @var array<string, mixed>|null $metadata */
        $metadata = $decodedMeta;
        $driverOption = $this->option('driver');
        $driver = is_string($driverOption) && trim($driverOption) !== '' ? trim($driverOption) : null;
        if ($driver !== null) {
            $metadata ??= [];
            $metadata['driver_kind'] = $driver;
        }

        $bound = $sync->bindProfile($workstation, $profile, $route, $namespace, $metadata);
        $this->line(json_encode($bound, JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }

    private function handleUnbind(WorkstationSyncService $sync): int
    {
        $workstation = $this->requireWorkstationUuid('unbind');
        $profile = $this->trimmedOption('profile');
        if ($workstation === null || $profile === '') {
            return $this->failWith('--workstation and --profile are required for unbind.', self::INVALID);
        }

        $namespace = WorkstationSyncService::DEFAULT_NAMESPACE;
        if ($this->laravel->bound(WorkstationRepository::class)) {
            $existing = $this->laravel->make(WorkstationRepository::class)->findBinding($workstation, $profile);
            if ($existing !== null) {
                $namespace = $existing->namespace;
            }
        }

        $unbound = $sync->bindProfile($workstation, $profile, null, $namespace);
        $this->line(json_encode($unbound, JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }

    private function handleStatus(WorkstationSyncService $sync): int
    {
        $rawWorkstation = $this->option('workstation');
        $workstationId = is_string($rawWorkstation) && trim($rawWorkstation) !== '' ? trim($rawWorkstation) : null;
        if ($workstationId !== null && ! Str::isUuid($workstationId)) {
            return $this->failWith("--workstation must be a valid UUID (got: {$workstationId}).", self::INVALID);
        }

        $report = $sync->statusReport($workstationId);
        $this->line(json_encode($report, JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }

    private function handleDisable(WorkstationSyncService $sync): int
    {
        $workstationId = $this->requireWorkstationUuid('disable');
        if ($workstationId === null) {
            return self::INVALID;
        }

        $sync->disableWorkstation($workstationId);
        $this->line(json_encode(['workstation_id' => $workstationId, 'enabled' => false], JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }

    private function handleEnable(WorkstationSyncService $sync): int
    {
        $workstationId = $this->requireWorkstationUuid('enable');
        if ($workstationId === null) {
            return self::INVALID;
        }

        $sync->enableWorkstation($workstationId);
        $this->line(json_encode(['workstation_id' => $workstationId, 'enabled' => true], JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }

    private function handleRotateToken(WorkstationSyncService $sync): int
    {
        $workstationId = $this->requireWorkstationUuid('rotate-token');
        if ($workstationId === null) {
            return self::INVALID;
        }

        $rotated = $sync->rotateWorkstationToken($workstationId);
        $this->line(json_encode($rotated, JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }

    private function handleDesiredRunning(WorkstationSyncService $sync, ?bool $desiredRunning, string $action): int
    {
        $workstationId = $this->requireWorkstationUuid($action);
        if ($workstationId === null) {
            return self::INVALID;
        }

        $profileOption = $this->option('profile');
        $profile = is_string($profileOption) && trim($profileOption) !== '' ? trim($profileOption) : null;
        $result = $sync->setProfilesDesiredRunning($workstationId, $desiredRunning, $profile);
        $this->line(json_encode($result, JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }

    private function handleSetDriver(WorkstationSyncService $sync): int
    {
        $workstationId = $this->requireWorkstationUuid('set-driver');
        if ($workstationId === null) {
            return self::INVALID;
        }

        $driver = $this->trimmedOption('driver');
        if ($driver === '' || DriverKind::tryFrom($driver) === null) {
            return $this->failWith('--driver must be one of: '.implode(', ', DriverKind::values()), self::INVALID);
        }

        $profileOption = $this->option('profile');
        $profile = is_string($profileOption) && trim($profileOption) !== '' ? trim($profileOption) : null;
        $result = $sync->setProfileDriverKind($workstationId, $driver, $profile);
        $this->line(json_encode($result, JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }

    private function handleReconcile(WorkstationSyncService $sync): int
    {
        $workstationId = $this->requireWorkstationUuid('reconcile');
        if ($workstationId === null) {
            return self::INVALID;
        }

        $sync->reconcileBindingsForWorkstation($workstationId);
        $this->line(json_encode(['workstation_id' => $workstationId, 'reconciled' => true], JSON_UNESCAPED_UNICODE | JSON_THROW_ON_ERROR));

        return self::SUCCESS;
    }

    private function trimmedOption(string $name): string
    {
        $value = $this->option($name);

        return is_string($value) ? trim($value) : '';
    }

    private function requireWorkstationUuid(string $action): ?string
    {
        $workstation = $this->trimmedOption('workstation');
        if ($workstation === '') {
            $this->error("--workstation is required for {$action}.");

            return null;
        }
        if (! Str::isUuid($workstation)) {
            $this->error("--workstation must be a valid UUID (got: {$workstation}).");

            return null;
        }

        return $workstation;
    }

    private function failWith(string $message, int $code = self::FAILURE): int
    {
        $this->error($message);

        return $code;
    }
}
