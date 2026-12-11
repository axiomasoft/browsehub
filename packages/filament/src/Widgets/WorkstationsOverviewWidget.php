<?php

declare(strict_types=1);

namespace BrowseHub\Filament\Widgets;

use BrowseHub\Application\Diagnostics\QueueInspector;
use Filament\Widgets\StatsOverviewWidget;
use Filament\Widgets\StatsOverviewWidget\Stat;
use Override;
use Packman\Attributes\Api;

/**
 * Filament stats overview widget reporting BrowseHub workstation, profile sync, and task queue metrics.
 */
#[Api(since: '1.0')]
final class WorkstationsOverviewWidget extends StatsOverviewWidget
{
    /** @return array<Stat> */
    #[Override]
    protected function getStats(): array
    {
        $summary = app(QueueInspector::class)->summary();

        return [
            Stat::make(__('browsehub-filament::browsehub.widget.workstations'), (string) $summary['workstations_total'])
                ->description(__('browsehub-filament::browsehub.widget.workstations_desc', [
                    'enabled' => $summary['workstations_enabled'],
                ]))
                ->color('primary'),
            Stat::make(__('browsehub-filament::browsehub.widget.bindings_applied'), (string) $summary['bindings_applied'])
                ->color('success'),
            Stat::make(__('browsehub-filament::browsehub.widget.tasks_pending'), (string) $summary['tasks_pending'])
                ->color($summary['tasks_pending'] > 0 ? 'warning' : 'gray'),
            Stat::make(__('browsehub-filament::browsehub.widget.tasks_leased'), (string) $summary['tasks_leased'])
                ->color('info'),
        ];
    }
}
