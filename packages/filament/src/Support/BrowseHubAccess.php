<?php

declare(strict_types=1);

namespace BrowseHub\Filament\Support;

use BrowseHub\Filament\BrowseHubPlugin;
use BrowseHub\Filament\Resources\Workstations\WorkstationResource;
use Filament\Facades\Filament;
use Illuminate\Database\Eloquent\Model;
use Packman\Attributes\Api;
use Packman\Filament\Contracts\FilamentSurfaceGate;
use Throwable;

/**
 * Neutral Packman authorization helper for BrowseHub Filament actions and resources.
 */
#[Api(since: '1.0')]
final class BrowseHubAccess
{
    public static function canPerform(string $action, ?Model $record = null): bool
    {
        try {
            $panel = Filament::getCurrentOrDefaultPanel();
            if ($panel === null || ! $panel->hasPlugin(BrowseHubPlugin::ID)) {
                return false;
            }

            $plugin = BrowseHubPlugin::current($panel);
            if (! app()->bound(FilamentSurfaceGate::class)) {
                return Filament::auth()->user() !== null;
            }

            return app(FilamentSurfaceGate::class)
                ->authorizeResource(WorkstationResource::class, $action, $record, $plugin)
                ->allowed();
        } catch (Throwable) {
            return false;
        }
    }

    public static function authorize(string $action, ?Model $record = null): void
    {
        abort_unless(self::canPerform($action, $record), 403);
    }
}
