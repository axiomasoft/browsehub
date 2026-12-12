<?php

declare(strict_types=1);

namespace BrowseHub\Laravel\Http\Controllers;

use BrowseHub\Application\Control\ControlOutbox;
use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Configuration\CentrifugoOptions;
use BrowseHub\Infrastructure\Eloquent\Workstation;
use Illuminate\Cache\RateLimiter;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use Illuminate\Validation\ValidationException;
use Packman\Attributes\Api;
use stdClass;

/**
 * Centrifugo connect and RPC proxy endpoints (`/api/browsehub/v1/centrifugo/*`).
 */
#[Api(since: '1.0')]
final readonly class ControlProxyController
{
    /** @var array<string, string> */
    private const array NO_STORE = ['Cache-Control' => 'no-store'];

    public function __construct(
        private WorkstationSyncService $sync,
        private WorkstationSyncController $workstations,
        private TaskController $tasks,
        private ControlOutbox $outbox,
        private CentrifugoOptions $options,
        private RateLimiter $rateLimiter,
    ) {}

    public function connect(Request $request): JsonResponse
    {
        if (! $this->isTrustedProxy($request)) {
            return response()->json([], 403, self::NO_STORE);
        }

        $workstation = $this->sync->authenticateWorkstation((string) $request->bearerToken());
        if (! $workstation instanceof Workstation || ! $workstation->enabled) {
            return response()->json(['error' => ['code' => 103, 'message' => 'permission denied']], 200, self::NO_STORE);
        }

        $result = ['user' => $workstation->id];
        if ($this->outbox->isEnabled()) {
            $subs = [];
            foreach ($this->outbox->channelsForWorkstation($workstation->id) as $channel) {
                $subs[$channel] = new stdClass;
            }
            $result['subs'] = $subs;
        }

        return response()->json(['result' => $result], 200, self::NO_STORE);
    }

    public function rpc(Request $request): JsonResponse
    {
        if (! $this->isTrustedProxy($request)) {
            return response()->json([], 403, self::NO_STORE);
        }

        $workstation = $this->sync->authenticateWorkstation((string) $request->bearerToken());
        if (! $workstation instanceof Workstation || ! $workstation->enabled || $request->input('user') !== $workstation->id) {
            return $this->result(401, ['error' => 'Unauthorized workstation.']);
        }

        $rateKey = 'browsehub-control-rpc:'.$workstation->id;
        if ($this->rateLimiter->tooManyAttempts($rateKey, $this->options->rpcRateLimitPerMinute)) {
            return $this->result(429, ['error' => 'Too many requests.'], $this->rateLimiter->availableIn($rateKey));
        }
        $this->rateLimiter->hit($rateKey);

        $method = $request->input('method');
        if (! in_array($method, ['browsehub:config', 'browsehub:next'], true)) {
            return $this->result(404, ['error' => 'Unknown BrowseHub RPC method.']);
        }

        $data = $request->input('data', []);
        if (! is_array($data)) {
            return $this->result(422, ['error' => 'RPC data must be an object.']);
        }

        $command = Request::create('/', 'POST', $data, server: [
            'HTTP_ACCEPT' => 'application/json',
            'HTTP_AUTHORIZATION' => 'Bearer '.$request->bearerToken(),
            'HTTP_X_BROWSEHUB_PROTOCOL' => '1',
        ]);

        try {
            $response = match ($method) {
                'browsehub:config' => $this->workstations->config($command),
                'browsehub:next' => $this->tasks->next($command),
            };
        } catch (ValidationException $exception) {
            return $this->result(422, ['error' => 'Invalid RPC parameters.', 'errors' => $exception->errors()]);
        }

        if ($method === 'browsehub:next' && $response->getStatusCode() === 204) {
            return $this->result(200, ['task' => null]);
        }

        $body = $response instanceof JsonResponse ? $response->getData(true) : null;

        return $this->result($response->getStatusCode(), is_array($body) ? $body : null);
    }

    private function isTrustedProxy(Request $request): bool
    {
        $expected = $this->options->proxyToken->reveal();

        return $expected !== ''
            && hash_equals($expected, (string) $request->header('X-BrowseHub-Control-Proxy'));
    }

    /** @param array<array-key, mixed>|null $body */
    private function result(int $status, ?array $body, ?int $retryAfter = null): JsonResponse
    {
        return response()->json([
            'result' => [
                'data' => [
                    'status' => $status,
                    'body' => $body,
                    'retry_after' => $retryAfter,
                ],
            ],
        ], 200, self::NO_STORE);
    }
}
