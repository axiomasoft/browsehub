<?php

declare(strict_types=1);

use BrowseHub\Contracts\Authorization\Authorizer;
use BrowseHub\Filament\BrowseHubPlugin;
use BrowseHub\Filament\Resources\Workstations\WorkstationResource;
use BrowseHub\Filament\Support\BrowseHubAccess;
use BrowseHub\Filament\Tests\FilamentTestCase;
use BrowseHub\Filament\Widgets\WorkstationsOverviewWidget;
use Illuminate\Foundation\Auth\User;
use Packman\Filament\Contracts\FilamentSurfaceGate;

uses(FilamentTestCase::class);

it('registers BrowseHubPlugin, WorkstationResource, OverviewWidget, and en/ru translations', function (): void {
    $manager = app('filament');
    $panel = $manager->getPanel('browsehub-test');
    $manager->setCurrentPanel($panel);
    $manager->bootCurrentPanel();

    $plugin = BrowseHubPlugin::get('browsehub-test');
    expect($plugin->getId())->toBe('browsehub')
        ->and($panel->getResources())->toContain(WorkstationResource::class)
        ->and($panel->getWidgets())->toContain(WorkstationsOverviewWidget::class);

    app()->setLocale('en');
    expect(__('browsehub-filament::browsehub.navigation.workstations'))->toBe('Workstations');

    app()->setLocale('ru');
    expect(__('browsehub-filament::browsehub.navigation.workstations'))->toBe('Браузерные узлы');

    expect(WorkstationResource::canViewAny())->toBeFalse();

    $user = new User;
    $user->forceFill(['id' => 1, 'name' => 'Operator', 'email' => 'op@example.test']);
    $this->actingAs($user);

    // Fail-closed by default via DenyAuthorizer until host binds an Authorizer policy.
    expect(BrowseHubAccess::canPerform('viewAny'))->toBeFalse();

    app()->instance(Authorizer::class, new class implements Authorizer
    {
        public function authorize(string $actorType, string $actorId, string $ability, ?string $resourceId = null, array $context = []): void {}
    });

    expect(BrowseHubAccess::canPerform('viewAny'))->toBeTrue();

    // Fail-closed when FilamentSurfaceGate is unbound even with an authenticated user.
    app()->offsetUnset(FilamentSurfaceGate::class);
    expect(BrowseHubAccess::canPerform('viewAny'))->toBeFalse();
});

it('keeps BrowseHubFilamentServiceProvider within 80 lines', function (): void {
    $lines = file(dirname(__DIR__, 2).'/src/BrowseHubFilamentServiceProvider.php');
    expect($lines)->toBeArray()
        ->and(count($lines))->toBeLessThanOrEqual(80);
});
