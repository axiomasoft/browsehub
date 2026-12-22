<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use BrowseHub\Domain\Enums\TaskFailureOutcome;
use BrowseHub\Domain\Enums\TaskStatus;
use BrowseHub\Infrastructure\Repositories\TaskRepository;
use InvalidArgumentException;
use LogicException;
use Packman\Attributes\Api;

/**
 * Typed immutable result for {@see TaskRepository::recordFailure()}.
 * Makes impossible outcome/status/attempts combinations unrepresentable.
 */
#[Api(since: '1.0')]
final readonly class TaskFailureResult
{
    private function __construct(
        public TaskFailureOutcome $outcome,
        public ?TaskStatus $status,
        public ?int $attempts,
    ) {}

    public static function requeued(int $attempts): self
    {
        if ($attempts < 1) {
            throw new InvalidArgumentException('Requeued task attempts must be >= 1.');
        }

        return new self(TaskFailureOutcome::Requeued, TaskStatus::Pending, $attempts);
    }

    public static function failed(int $attempts): self
    {
        if ($attempts < 1) {
            throw new InvalidArgumentException('Failed task attempts must be >= 1.');
        }

        return new self(TaskFailureOutcome::Failed, TaskStatus::Failed, $attempts);
    }

    public static function notFound(): self
    {
        return new self(TaskFailureOutcome::NotFound, null, null);
    }

    public static function forbidden(): self
    {
        return new self(TaskFailureOutcome::Forbidden, null, null);
    }

    public static function leaseSuperseded(): self
    {
        return new self(TaskFailureOutcome::LeaseSuperseded, null, null);
    }

    public function isTransitioned(): bool
    {
        return $this->outcome->isTransitioned();
    }

    public function transitionedStatus(): TaskStatus
    {
        if (! $this->status instanceof TaskStatus) {
            throw new LogicException("Task failure outcome '{$this->outcome->value}' has no transitioned status.");
        }

        return $this->status;
    }

    public function transitionedAttempts(): int
    {
        if (! is_int($this->attempts)) {
            throw new LogicException("Task failure outcome '{$this->outcome->value}' has no transitioned attempts count.");
        }

        return $this->attempts;
    }

    /**
     * Backward-compatible array projection matching the legacy `markFailed()` return shape.
     *
     * @return array{outcome: 'requeued'|'failed'|'not_found'|'forbidden'|'lease_superseded', status?: string, attempts?: int}
     */
    public function toArray(): array
    {
        if ($this->isTransitioned()) {
            return [
                'outcome' => $this->outcome->value,
                'status' => $this->transitionedStatus()->value,
                'attempts' => $this->transitionedAttempts(),
            ];
        }

        return ['outcome' => $this->outcome->value];
    }
}
