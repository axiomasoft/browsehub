<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use Packman\Attributes\Api;

/**
 * Non-secret descriptor of an egress route used for binding revision calculation and claim eligibility.
 */
#[Api(since: '1.0')]
final readonly class RouteDescriptor
{
    public function __construct(
        public string $routeRef,
        public string $routeKey,
        public int $revision = 1,
        public int $endpointRevision = 1,
        public int $credentialVersion = 1,
        public bool $isDirect = false,
        public bool $enabled = true,
        public bool $isRetired = false,
        public bool $isUnhealthy = false,
        public bool $unsupportedProtocol = false,
    ) {}
}
