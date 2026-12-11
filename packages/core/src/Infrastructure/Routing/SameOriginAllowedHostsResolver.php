<?php

declare(strict_types=1);

namespace BrowseHub\Infrastructure\Routing;

use BrowseHub\Configuration\TasksOptions;
use BrowseHub\Contracts\Routing\AllowedHostsResolver;
use BrowseHub\Infrastructure\Eloquent\Task;
use Override;
use Packman\Attributes\Api;

/**
 * Default redirect-host resolver permitting exact lowercase origin host and configured `tasks.allowed_hosts`.
 */
#[Api(since: '1.0')]
final readonly class SameOriginAllowedHostsResolver implements AllowedHostsResolver
{
    public function __construct(
        private TasksOptions $tasksOptions,
    ) {}

    /** @return list<string> */
    #[Override]
    public function resolveForUrl(string $targetUrl, ?Task $task = null): array
    {
        $hosts = [];
        $sourceHost = parse_url($targetUrl, PHP_URL_HOST);
        if (is_string($sourceHost) && $sourceHost !== '') {
            $hosts[] = strtolower($sourceHost);
        }

        foreach ($this->tasksOptions->allowedHosts as $host) {
            if ($host !== '' && ! str_contains($host, '*')) {
                $hosts[] = strtolower($host);
            }
        }

        if ($task !== null && is_array($task->allowed_redirect_hosts)) {
            foreach ($task->allowed_redirect_hosts as $host) {
                if ($host !== '' && ! str_contains($host, '*')) {
                    $hosts[] = strtolower($host);
                }
            }
        }

        return array_values(array_unique($hosts));
    }
}
