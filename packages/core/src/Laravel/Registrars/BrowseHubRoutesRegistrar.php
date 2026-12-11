<?php

declare(strict_types=1);

namespace BrowseHub\Laravel\Registrars;

use BrowseHub\Configuration\BrowseHubOptions;
use BrowseHub\Laravel\Http\Controllers\ControlProxyController;
use BrowseHub\Laravel\Http\Controllers\TaskController;
use BrowseHub\Laravel\Http\Controllers\WorkstationSyncController;
use Illuminate\Contracts\Foundation\Application;
use Illuminate\Foundation\Http\Middleware\ValidatePostSize;
use Illuminate\Routing\Router;
use Override;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;
use Packman\Foundation\Contracts\PackageRegistrar;

/**
 * Registers BrowseHub HTTP v1 control-plane and Centrifugo proxy routes.
 */
#[Spi(kind: SpiKind::Call, since: '1.0')]
final class BrowseHubRoutesRegistrar implements PackageRegistrar
{
    #[Override]
    public function register(Application $app): void {}

    #[Override]
    public function boot(Application $app): void
    {
        $options = $app->make(BrowseHubOptions::class);
        $routes = $options->routes;
        /** @var Router $router */
        $router = $app->make('router');

        $apiMiddleware = [...$routes->middleware, 'throttle:'.$routes->rateLimitPerMinute.',1'];
        $centrifugoMiddleware = [...$routes->middleware, 'throttle:'.$routes->centrifugoRateLimitPerMinute.',1'];

        $router->group([
            'prefix' => $routes->prefix,
            'middleware' => $apiMiddleware,
            'excluded_middleware' => ['web'],
        ], static function (Router $group): void {
            $group->get('config', [WorkstationSyncController::class, 'config'])->name('browsehub.v1.config');
            $group->post('ack', [WorkstationSyncController::class, 'ack'])->name('browsehub.v1.ack');
            $group->post('tasks/next', [TaskController::class, 'next'])->name('browsehub.v1.tasks.next');
            $group->post('tasks/{task}/heartbeat', [TaskController::class, 'heartbeat'])
                ->whereUuid('task')->name('browsehub.v1.tasks.heartbeat');
            $group->post('tasks/{task}/fail', [TaskController::class, 'fail'])
                ->whereUuid('task')->name('browsehub.v1.tasks.fail');
            $group->post('tasks/{task}/multipart/start', [TaskController::class, 'multipartStart'])
                ->whereUuid('task')->name('browsehub.v1.tasks.multipart.start');
            $group->post('tasks/{task}/multipart/complete', [TaskController::class, 'multipartComplete'])
                ->whereUuid('task')->name('browsehub.v1.tasks.multipart.complete');
        });

        $router->group([
            'prefix' => $routes->prefix.'/centrifugo',
            'middleware' => $centrifugoMiddleware,
            'excluded_middleware' => ['web'],
        ], static function (Router $group): void {
            $group->post('connect', [ControlProxyController::class, 'connect'])->name('browsehub.v1.centrifugo.connect');
            $group->post('rpc', [ControlProxyController::class, 'rpc'])->name('browsehub.v1.centrifugo.rpc');
        });

        // Streaming binary upload: MUST bypass ValidatePostSize and any JSON depth middleware.
        $router->post($routes->prefix.'/tasks/{task}/upload', [TaskController::class, 'upload'])
            ->whereUuid('task')
            ->middleware(['throttle:'.$routes->uploadRateLimitPerMinute.',1'])
            ->withoutMiddleware(['web', ValidatePostSize::class, ...$routes->middleware])
            ->name('browsehub.v1.tasks.upload');
    }
}
