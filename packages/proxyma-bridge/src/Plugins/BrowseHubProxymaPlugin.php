<?php

declare(strict_types=1);

namespace BrowseHub\ProxymaBridge\Plugins;

use BrowseHub\Contracts\Proxy\ProxyProvider;
use BrowseHub\ProxymaBridge\ProxymaRouteAdapter;
use Override;
use Packman\Attributes\Api;
use Packman\Extensions\Concerns\Composition\ContributesToSlots;
use Packman\Extensions\Contracts\Composition\WithSlots;
use Packman\Plugins\Contracts\Registry\ExtensionPlugin;
use Packman\Plugins\Data\Plugin\PluginManifest;
use Packman\Plugins\Laravel\PluginRegistrar;

/**
 * Packman plugin declaring the integration bridge between `axiomasoft.browsehub` and `axiomasoft.proxyma`.
 */
#[Api(since: '1.0')]
final class BrowseHubProxymaPlugin implements ExtensionPlugin, WithSlots
{
    use ContributesToSlots;

    #[Override]
    public function manifest(): PluginManifest
    {
        return new PluginManifest(
            id: 'axiomasoft.browsehub-proxyma',
            version: '1.0.0',
            requires: ['axiomasoft.browsehub', 'axiomasoft.proxyma'],
            resourceRoot: dirname(__DIR__, 2),
            databases: ['pgsql'],
        );
    }

    #[Override]
    public function register(PluginRegistrar $registrar): void {}

    /** @return list<array{slot: class-string, id: string, implementation: class-string, priority?: int, key?: string|null}> */
    #[Override]
    public function slotContributions(): array
    {
        return [
            ['slot' => ProxyProvider::class, 'id' => 'proxyma', 'key' => 'proxyma', 'implementation' => ProxymaRouteAdapter::class, 'priority' => 50],
        ];
    }
}
