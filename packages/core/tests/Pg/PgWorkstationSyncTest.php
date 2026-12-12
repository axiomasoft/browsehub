<?php

declare(strict_types=1);

use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Core\Tests\Support\PgTestCase;
use BrowseHub\Domain\Dto\RouteDescriptor;
use BrowseHub\Domain\Enums\DriverKind;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Str;

require_once __DIR__.'/../Support/PgTestCase.php';

uses(PgTestCase::class)->group('pg');

/** @return array{0: WorkstationSyncService, 1: string, 2: string} service, workstation id, applied generation of p01 */
function bhAppliedProfile(PgTestCase $test, ?string $poolKey = null): array
{
    $sync = app(WorkstationSyncService::class);
    $ws = $sync->registerWorkstation('ws-'.Str::random(6), $poolKey)['workstation_id'];
    $generation = $sync->bindProfile($ws, 'p01', 'route-a')['desired_generation'];
    $ack = $sync->recordAckBatch($ws, [[
        'profile_name' => 'p01',
        'desired_generation' => $generation,
        'applied_generation' => $generation,
        'apply_status' => 'applied',
    ]]);
    expect($ack['updated'])->toBe(1);

    return [$sync, $ws, $generation];
}

/** @param array<string, mixed> $item */
function bhAck(WorkstationSyncService $sync, string $ws, array $item): int
{
    return $sync->recordAckBatch($ws, [['profile_name' => 'p01', ...$item]])['updated'];
}

it('derives every desired-generation mode from the binding and route state', function (
    ?string $routeRef,
    ?RouteDescriptor $route,
    bool $removed,
    bool $allowDirect,
    string $generation,
    string $mode,
    ?string $blockReason,
): void {
    $descriptor = app(WorkstationSyncService::class)->computeDesiredDescriptor(7, $routeRef, $route, $removed, $allowDirect);

    expect($descriptor['generation'])->toBe($generation)
        ->and($descriptor['mode'])->toBe($mode)
        ->and($descriptor['block_reason'])->toBe($blockReason)
        ->and($descriptor['expected_status'])->toBe($mode === 'blocked' ? 'blocked' : 'applied');
})->with([
    'removed from profile' => ['route-a', null, true, false, 'b7:removed_from_profile', 'blocked', 'removed_from_profile'],
    'unbound' => [null, null, false, false, 'b7:unbound', 'blocked', 'unbound'],
    'direct without route' => [null, null, false, true, 'b7:direct', 'direct', null],
    'route missing' => ['route-x', null, false, false, 'b7:route_missing', 'blocked', 'route_missing'],
    'route disabled' => ['route-a', new RouteDescriptor('route-a', 'k', 2, 3, 4, enabled: false), false, false, 'b7:r2:disabled', 'blocked', 'route_disabled'],
    'route retired' => ['route-a', new RouteDescriptor('route-a', 'k', 2, 3, 4, isRetired: true), false, false, 'b7:r2:disabled', 'blocked', 'route_retired'],
    'direct route forbidden' => ['route-d', new RouteDescriptor('route-d', 'k', 2, 3, 4, isDirect: true), false, false, 'b7:r2:direct_forbidden', 'blocked', 'direct_route_forbidden'],
    'direct route unhealthy' => ['route-d', new RouteDescriptor('route-d', 'k', 2, 3, 4, isDirect: true, isUnhealthy: true), false, true, 'b7:r2:unhealthy', 'blocked', 'route_unhealthy'],
    'direct route' => ['route-d', new RouteDescriptor('route-d', 'k', 2, 3, 4, isDirect: true), false, true, 'b7:r2:direct', 'direct', null],
    'unsupported protocol' => ['route-a', new RouteDescriptor('route-a', 'k', 2, 3, 4, unsupportedProtocol: true), false, false, 'b7:r2:e3:unsupported_protocol', 'blocked', 'unsupported_protocol'],
    'proxy unhealthy' => ['route-a', new RouteDescriptor('route-a', 'k', 2, 3, 4, isUnhealthy: true), false, false, 'b7:r2:e3:c4:unhealthy', 'blocked', 'route_unhealthy'],
    'proxy' => ['route-a', new RouteDescriptor('route-a', 'k', 2, 3, 4), false, false, 'b7:r2:e3:c4', 'proxy', null],
]);

it('orders generation tuples numerically and recognises blocked suffixes', function (): void {
    $sync = app(WorkstationSyncService::class);

    expect($sync->compareGenerations('b10:r1:e1:c1', 'b9:r9:e9:c9'))->toBe(1)
        ->and($sync->compareGenerations('b2:r3:e1:c1', 'b2:r10:e1:c1'))->toBe(-1)
        ->and($sync->compareGenerations('b2:r3:e4:c5', 'b2:r3:e4:c5:unhealthy'))->toBe(0)
        ->and($sync->compareGenerations('b2:direct', 'b2:r0:e0:c0'))->toBe(0)
        ->and($sync->compareGenerations('garbage', 'b1'))->toBe(0)
        ->and($sync->parseGenerationTuple('b3:r2:direct'))->toBe([3, 2, 0, 0])
        ->and($sync->parseGenerationTuple('x1'))->toBeNull()
        ->and($sync->isBlockedGeneration('b1:r2:e3:c4:secret_missing'))->toBeTrue()
        ->and($sync->isBlockedGeneration('b1:r2:e3:c4'))->toBeFalse()
        ->and($sync->isBlockedGeneration('b1:direct'))->toBeFalse();
});

it('accepts only acks for the current desired generation that do not move backwards', function (): void {
    [$sync, $ws, $generation] = bhAppliedProfile($this);

    // Stale desired generation (the worker acks a config that has since been superseded).
    expect(bhAck($sync, $ws, ['desired_generation' => 'b0:r2:e3:c4', 'applied_generation' => 'b0:r2:e3:c4', 'apply_status' => 'applied']))->toBe(0)
        // Applied generation from the future.
        ->and(bhAck($sync, $ws, ['desired_generation' => $generation, 'applied_generation' => 'b9:r2:e3:c4', 'apply_status' => 'applied']))->toBe(0)
        // "applied" must apply exactly the desired generation.
        ->and(bhAck($sync, $ws, ['desired_generation' => $generation, 'applied_generation' => null, 'apply_status' => 'applied']))->toBe(0)
        // Unknown profile.
        ->and($sync->recordAckBatch($ws, [['profile_name' => 'p99', 'desired_generation' => $generation, 'apply_status' => 'error']])['updated'])->toBe(0)
        // A failure report without a generation keeps the applied one and sanitises the error.
        ->and(bhAck($sync, $ws, ['desired_generation' => $generation, 'apply_status' => 'proxy_auth_failed', 'apply_error' => ' auth http://user:pa55@198.51.100.1:3128 rejected ']))->toBe(1);

    $row = $this->db->table('bh_profile_bindings')->where('workstation_id', $ws)->first(['applied_generation', 'apply_status', 'apply_error']);
    expect($row?->applied_generation)->toBe($generation)
        ->and($row?->apply_status)->toBe('proxy_auth_failed')
        ->and($row?->apply_error)->toBe('auth http://[redacted]:[redacted]@198.51.100.1:3128 rejected');

    // A newer desired generation cannot be acked with an older applied generation.
    $next = $sync->bindProfile($ws, 'p01', 'route-a')['desired_generation'];
    expect(bhAck($sync, $ws, ['desired_generation' => $next, 'applied_generation' => 'b0:r2:e3:c4', 'apply_status' => 'pending_sync']))->toBe(0)
        ->and(bhAck($sync, $ws, ['desired_generation' => $next, 'applied_generation' => $next, 'apply_status' => 'applied']))->toBe(1);
});

it('rejects malformed ack items before touching the database', function (array $item, string $message): void {
    [$sync, $ws] = bhAppliedProfile($this);

    expect(fn () => $sync->recordAckBatch($ws, [$item]))->toThrow(InvalidArgumentException::class, $message);
})->with([
    'bad profile' => [['profile_name' => 'P 1', 'desired_generation' => 'b1', 'apply_status' => 'applied'], 'Profile name'],
    'bad status' => [['profile_name' => 'p01', 'desired_generation' => 'b1', 'apply_status' => 'done'], 'Invalid apply_status'],
    'bad desired' => [['profile_name' => 'p01', 'desired_generation' => 'v1', 'apply_status' => 'applied'], 'desired_generation'],
    'bad applied' => [['profile_name' => 'p01', 'desired_generation' => 'b1', 'applied_generation' => 'b1;drop', 'apply_status' => 'applied'], 'applied_generation'],
]);

it('explains every claim-eligibility refusal and returns the pools of an applied profile', function (): void {
    [$sync, $ws, $generation] = bhAppliedProfile($this, 'pool-alpha');

    $eligible = $sync->checkClaimEligibility($ws, 'p01');
    expect($eligible['eligible'])->toBeTrue()
        ->and($eligible['pool_keys'])->toBe(['pool-alpha'])
        ->and($eligible['direct_only'])->toBeFalse()
        ->and($sync->checkClaimEligibility($ws, 'p01', 'pool-alpha', $generation)['eligible'])->toBeTrue()
        ->and($sync->checkClaimEligibility($ws, 'p01', 'pool-beta')['reason'])->toBe('wrong_route_pool')
        ->and($sync->checkClaimEligibility($ws, 'p01', null, 'b0:r2:e3:c4')['reason'])->toBe('stale_applied_generation')
        ->and($sync->checkClaimEligibility($ws, 'p02')['reason'])->toBe('missing')
        ->and($sync->checkClaimEligibility((string) Str::uuid(), 'p01')['reason'])->toBe('workstation_disabled');

    $sync->bindProfile($ws, 'p01', 'route-b');
    expect($sync->checkClaimEligibility($ws, 'p01')['reason'])->toBe('not_applied');

    $sync->disableWorkstation($ws);
    expect($sync->checkClaimEligibility($ws, 'p01')['reason'])->toBe('workstation_disabled');
});

it('rotates and revokes workstation credentials', function (): void {
    $sync = app(WorkstationSyncService::class);
    $created = $sync->registerWorkstation('  ws-creds  ', ' pool-alpha ');
    expect($created['name'])->toBe('ws-creds')
        ->and($created['route_pool_key'])->toBe('pool-alpha')
        ->and($sync->authenticateWorkstation($created['token'])?->id)->toBe($created['workstation_id']);

    $rotated = $sync->rotateWorkstationToken($created['workstation_id']);
    expect($sync->authenticateWorkstation($created['token']))->toBeNull()
        ->and($sync->authenticateWorkstation($rotated['token'])?->id)->toBe($created['workstation_id']);

    $sync->disableWorkstation($created['workstation_id']);
    expect($sync->authenticateWorkstation($rotated['token'])?->enabled)->toBeFalse();
    $sync->enableWorkstation($created['workstation_id']);
    expect($sync->authenticateWorkstation($rotated['token'])?->enabled)->toBeTrue()
        ->and(fn () => $sync->rotateWorkstationToken((string) Str::uuid()))->toThrow(DomainException::class)
        ->and(fn () => $sync->disableWorkstation((string) Str::uuid()))->toThrow(DomainException::class)
        ->and(fn () => $sync->enableWorkstation((string) Str::uuid()))->toThrow(DomainException::class)
        ->and(fn () => $sync->registerWorkstation('   '))->toThrow(InvalidArgumentException::class);
});

it('toggles desired_running without bumping the binding revision', function (): void {
    [$sync, $ws] = bhAppliedProfile($this);
    $sync->bindProfile($ws, 'p02', 'route-b');

    expect($sync->setProfilesDesiredRunning($ws, false)['updated_profiles'])->toBe(['p01', 'p02'])
        ->and($sync->setProfilesDesiredRunning($ws, true, 'p02')['updated_profiles'])->toBe(['p02']);

    $meta = fn (string $profile): mixed => json_decode((string) $this->db->table('bh_profile_bindings')
        ->where('workstation_id', $ws)->where('profile_name', $profile)->value('metadata'), true);
    expect($meta('p01'))->toBe(['desired_running' => false])
        ->and($meta('p02'))->toBe(['desired_running' => true]);

    $sync->setProfilesDesiredRunning($ws, null);
    expect($meta('p01'))->toBe([])
        ->and($this->db->table('bh_profile_bindings')->where('workstation_id', $ws)->where('profile_name', 'p01')->value('binding_revision'))->toBe(1)
        ->and(fn () => $sync->setProfilesDesiredRunning($ws, true, 'p99'))->toThrow(DomainException::class)
        ->and(fn () => $sync->setProfilesDesiredRunning('not-a-uuid', true))->toThrow(InvalidArgumentException::class);
});

it('switches the driver kind with a new binding revision and generation', function (): void {
    [$sync, $ws, $generation] = bhAppliedProfile($this);

    $result = $sync->setProfileDriverKind($ws, DriverKind::ChromiumCdp->value, 'p01');
    $row = $this->db->table('bh_profile_bindings')->where('workstation_id', $ws)->first(['binding_revision', 'desired_generation', 'apply_status', 'metadata']);

    expect($result['updated_profiles'])->toBe(['p01'])
        ->and($row?->binding_revision)->toBe(2)
        ->and($row?->desired_generation)->toBe('b2'.substr($generation, 2))
        ->and($row?->apply_status)->toBe('pending_sync')
        ->and(json_decode((string) $row?->metadata, true))->toBe(['driver_kind' => DriverKind::ChromiumCdp->value])
        ->and(fn () => $sync->setProfileDriverKind($ws, 'netscape'))->toThrow(InvalidArgumentException::class)
        ->and(fn () => $sync->setProfileDriverKind($ws, DriverKind::YandexMv3->value, 'p99'))->toThrow(DomainException::class);
});

it('reports per-profile sync state and auto-manages pool bindings', function (): void {
    [$sync, $ws, $generation] = bhAppliedProfile($this, 'pool-alpha');

    // /config auto-binds the pool's other route (route-a is already bound to p01).
    $profiles = $sync->desiredConfigForWorkstation($ws)['profiles'];
    expect(array_column($profiles, 'route_ref'))->toEqualCanonicalizing(['route-a', 'route-b']);

    $report = collect($sync->statusReport($ws))->keyBy('profile_name');
    $auto = $report->first(static fn (array $row): bool => $row['route_ref'] === 'route-b');
    expect($report['p01']['in_sync'])->toBeTrue()
        ->and($report['p01']['desired_generation'])->toBe($generation)
        ->and($report['p01']['driver_kind'])->toBe(WorkstationSyncService::DEFAULT_DRIVER_KIND)
        ->and($auto['in_sync'])->toBeFalse()
        ->and($auto['apply_status'])->toBe('pending_sync');
});

it('drives the workstation lifecycle through the artisan command', function (): void {
    $run = static function (array $arguments): array {
        $code = Artisan::call('browsehub:workstation', $arguments);
        $lines = array_values(array_filter(explode("\n", trim(Artisan::output())), static fn (string $l): bool => str_starts_with($l, '{') || str_starts_with($l, '[')));

        return [$code, $lines === [] ? null : json_decode(end($lines), true)];
    };

    [$code, $created] = $run(['action' => 'register', '--name' => 'ws-cli']);
    expect($code)->toBe(0)->and($created['name'])->toBe('ws-cli');
    $ws = $created['workstation_id'];

    [$code, $bound] = $run(['action' => 'bind', '--workstation' => $ws, '--profile' => 'p01', '--route' => 'route-a', '--driver' => 'chromium_cdp']);
    expect($code)->toBe(0)->and($bound['binding_revision'])->toBe(1);

    expect($run(['action' => 'status', '--workstation' => $ws])[1][0]['driver_kind'])->toBe('chromium_cdp')
        ->and($run(['action' => 'stop-profiles', '--workstation' => $ws])[1]['updated_profiles'])->toBe(['p01'])
        ->and($run(['action' => 'set-driver', '--workstation' => $ws, '--driver' => 'yandex_mv3'])[1]['driver_kind'])->toBe('yandex_mv3')
        ->and($run(['action' => 'reconcile', '--workstation' => $ws])[1]['reconciled'])->toBeTrue()
        ->and($run(['action' => 'rotate-token', '--workstation' => $ws])[1]['workstation_id'])->toBe($ws)
        ->and($run(['action' => 'disable', '--workstation' => $ws])[1]['enabled'])->toBeFalse()
        ->and($run(['action' => 'enable', '--workstation' => $ws])[1]['enabled'])->toBeTrue()
        ->and($run(['action' => 'unbind', '--workstation' => $ws, '--profile' => 'p01'])[1]['route_ref'])->toBeNull()
        ->and($run(['action' => 'bind', '--workstation' => $ws, '--profile' => 'p01', '--route' => 'route-a', '--metadata' => '[1]'])[0])->toBe(2)
        ->and($run(['action' => 'set-driver', '--workstation' => $ws, '--driver' => 'netscape'])[0])->toBe(2)
        ->and($run(['action' => 'disable', '--workstation' => 'nope'])[0])->toBe(2)
        ->and($run(['action' => 'disable', '--workstation' => (string) Str::uuid()])[0])->toBe(1)
        ->and($run(['action' => 'explode'])[0])->toBe(2);
});
