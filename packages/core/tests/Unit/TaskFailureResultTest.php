<?php

declare(strict_types=1);

use BrowseHub\Domain\Dto\TaskFailureResult;
use BrowseHub\Domain\Enums\TaskFailureOutcome;
use BrowseHub\Domain\Enums\TaskStatus;

it('enforces TaskFailureResult invariants for transitioned and non-transitioned outcomes', function (): void {
    $requeued = TaskFailureResult::requeued(1);
    expect($requeued->outcome)->toBe(TaskFailureOutcome::Requeued)
        ->and($requeued->isTransitioned())->toBeTrue()
        ->and($requeued->transitionedStatus())->toBe(TaskStatus::Pending)
        ->and($requeued->transitionedAttempts())->toBe(1)
        ->and($requeued->toArray())->toBe(['outcome' => 'requeued', 'status' => 'pending', 'attempts' => 1]);

    $failed = TaskFailureResult::failed(3);
    expect($failed->outcome)->toBe(TaskFailureOutcome::Failed)
        ->and($failed->isTransitioned())->toBeTrue()
        ->and($failed->transitionedStatus())->toBe(TaskStatus::Failed)
        ->and($failed->transitionedAttempts())->toBe(3)
        ->and($failed->toArray())->toBe(['outcome' => 'failed', 'status' => 'failed', 'attempts' => 3]);

    foreach ([
        [TaskFailureResult::notFound(), TaskFailureOutcome::NotFound, 'not_found'],
        [TaskFailureResult::forbidden(), TaskFailureOutcome::Forbidden, 'forbidden'],
        [TaskFailureResult::leaseSuperseded(), TaskFailureOutcome::LeaseSuperseded, 'lease_superseded'],
    ] as [$result, $expectedOutcome, $wire]) {
        expect($result->outcome)->toBe($expectedOutcome)
            ->and($result->isTransitioned())->toBeFalse()
            ->and($result->status)->toBeNull()
            ->and($result->attempts)->toBeNull()
            ->and($result->toArray())->toBe(['outcome' => $wire])
            ->and(fn (): TaskStatus => $result->transitionedStatus())->toThrow(LogicException::class)
            ->and(fn (): int => $result->transitionedAttempts())->toThrow(LogicException::class);
    }

    expect(fn (): TaskFailureResult => TaskFailureResult::requeued(0))->toThrow(InvalidArgumentException::class)
        ->and(fn (): TaskFailureResult => TaskFailureResult::requeued(-1))->toThrow(InvalidArgumentException::class)
        ->and(fn (): TaskFailureResult => TaskFailureResult::failed(0))->toThrow(InvalidArgumentException::class)
        ->and(fn (): TaskFailureResult => TaskFailureResult::failed(-2))->toThrow(InvalidArgumentException::class);

    $ctor = new ReflectionMethod(TaskFailureResult::class, '__construct');
    expect($ctor->isPrivate())->toBeTrue();
});
