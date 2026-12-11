<?php

declare(strict_types=1);

namespace BrowseHub\Filament;

use BrowseHub\Filament\Resources\Workstations\WorkstationResource;
use BrowseHub\Filament\Widgets\WorkstationsOverviewWidget;
use Filament\Facades\Filament;
use Filament\Panel;
use LogicException;
use Override;
use Packman\Attributes\Api;
use Packman\Filament\Contracts\FilamentPanelPlugin;
use UnitEnum;

/**
 * Filament panel plugin registering BrowseHub workstation resources, widgets, and Packman enforcement metadata.
 */
#[Api(since: '1.0')]
class BrowseHubPlugin implements FilamentPanelPlugin
{
    public const string ID = 'browsehub';

    private ?string $guardPanel = null;

    private bool $enforced = false;

    /** @var array{resources: list<string>, pages: list<string>, widgets: list<string>} */
    private array $exclude = [
        'resources' => [],
        'pages' => [],
        'widgets' => [],
    ];

    /** @var list<string> */
    private array $abilities = ['viewAny', 'view', 'create', 'update'];

    private string|UnitEnum|null $navigationGroup = null;

    private int $navigationSort = 50;

    private bool $withWidgets = true;

    public static function make(): static
    {
        $plugin = app(static::class);

        if (! $plugin instanceof static) {
            throw new LogicException('Expected instance of '.static::class.'.');
        }

        return $plugin;
    }

    public static function current(Panel $panel): static
    {
        if (! $panel->hasPlugin(self::ID)) {
            throw new LogicException('Filament panel "'.$panel->getId().'" does not have '.static::class.' registered.');
        }

        $plugin = $panel->getPlugin(self::ID);

        if (! $plugin instanceof static) {
            throw new LogicException('Expected instance of '.static::class.'.');
        }

        return $plugin;
    }

    public static function get(?string $filamentPanel = null): static
    {
        $panel = $filamentPanel === null ? Filament::getCurrentOrDefaultPanel() : Filament::getPanel($filamentPanel);

        if (! $panel instanceof Panel) {
            throw new LogicException('Filament panel "'.($filamentPanel ?? 'default').'" could not be resolved.');
        }

        return self::current($panel);
    }

    #[Override]
    public function getId(): string
    {
        return self::ID;
    }

    public function guardPanel(?string $panel): static
    {
        $this->guardPanel = $panel;

        return $this;
    }

    #[Override]
    public function getGuardPanel(): ?string
    {
        return $this->guardPanel;
    }

    public function enforce(bool $enforced = true): static
    {
        $this->enforced = $enforced;

        return $this;
    }

    #[Override]
    public function isEnforced(): bool
    {
        return $this->enforced;
    }

    /** @param array{resources?: list<string>, pages?: list<string>, widgets?: list<string>} $exclude */
    public function exclude(array $exclude): static
    {
        $this->exclude = [
            'resources' => $exclude['resources'] ?? [],
            'pages' => $exclude['pages'] ?? [],
            'widgets' => $exclude['widgets'] ?? [],
        ];

        return $this;
    }

    /** @return array{resources: list<string>, pages: list<string>, widgets: list<string>} */
    #[Override]
    public function getExclude(): array
    {
        return $this->exclude;
    }

    /** @param list<string> $abilities */
    public function abilities(array $abilities): static
    {
        $this->abilities = $abilities;

        return $this;
    }

    /** @return list<string> */
    #[Override]
    public function getAbilities(): array
    {
        return $this->abilities;
    }

    public function navigationGroup(string|UnitEnum|null $group): static
    {
        $this->navigationGroup = $group;

        return $this;
    }

    public function getNavigationGroup(): string|UnitEnum|null
    {
        if ($this->navigationGroup !== null) {
            return $this->navigationGroup;
        }

        $translated = __('browsehub-filament::browsehub.navigation.group');

        return is_string($translated) ? $translated : null;
    }

    public function navigationSort(int $sort): static
    {
        $this->navigationSort = $sort;

        return $this;
    }

    public function getNavigationSort(): int
    {
        return $this->navigationSort;
    }

    public function withWidgets(bool $enabled = true): static
    {
        $this->withWidgets = $enabled;

        return $this;
    }

    #[Override]
    public function register(Panel $panel): void
    {
        if (! in_array(WorkstationResource::class, $this->exclude['resources'], true)) {
            $panel->resources([WorkstationResource::class]);
        }

        if ($this->withWidgets && ! in_array(WorkstationsOverviewWidget::class, $this->exclude['widgets'], true)) {
            $panel->widgets([WorkstationsOverviewWidget::class]);
        }
    }

    #[Override]
    public function boot(Panel $panel): void {}
}
