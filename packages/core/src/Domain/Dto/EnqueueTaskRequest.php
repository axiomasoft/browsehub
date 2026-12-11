<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use BrowseHub\Application\Tasks\TaskQueueService;
use BrowseHub\Domain\Enums\OperationKind;
use Packman\Attributes\Api;

/**
 * Input command for idempotent task enqueueing via {@see TaskQueueService::enqueue()}.
 */
#[Api(since: '1.0')]
final readonly class EnqueueTaskRequest
{
    /**
     * @param  list<string>  $allowedRedirectHosts
     * @param  array<string, mixed>  $contextPayload
     */
    public function __construct(
        public string $consumerKey,
        public string $consumerRef,
        public string $idempotencyKey,
        public OperationKind $operationKind,
        public string $targetUrl,
        public string $routePoolKey,
        public ?string $namespace = null,
        public ?string $refererUrl = null,
        public array $allowedRedirectHosts = [],
        public ?string $expectedFilename = null,
        public ?string $challengeProfileKey = null,
        public bool $allowHtml = false,
        public int $maxBytes = 268435456,
        public array $contextPayload = [],
        public ?string $taskId = null,
    ) {}
}
