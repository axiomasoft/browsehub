<?php

declare(strict_types=1);

namespace BrowseHub\Laravel\Http\Controllers;

use BrowseHub\Application\Sync\WorkstationSyncService;
use BrowseHub\Errors\BrowseHubErrorCode;
use BrowseHub\Infrastructure\Eloquent\Workstation;
use Illuminate\Contracts\Validation\Factory as ValidatorFactory;
use Illuminate\Http\JsonResponse;
use Illuminate\Http\Request;
use InvalidArgumentException;
use Packman\Attributes\Api;

/**
 * Control-plane synchronization endpoints (`GET /config`, `POST /ack`) for BrowseHub workers.
 */
#[Api(since: '1.0')]
final readonly class WorkstationSyncController
{
    /** @var array<string, string> */
    private const array NO_STORE = ['Cache-Control' => 'no-store'];

    public function __construct(
        private WorkstationSyncService $sync,
        private ValidatorFactory $validator,
    ) {}

    public function config(Request $request): JsonResponse
    {
        if ($this->unsupportedProtocol($request)) {
            return $this->error(
                'Unsupported BrowseHub protocol version.',
                426,
                BrowseHubErrorCode::ProtocolUnsupported->wireCode(),
            );
        }

        $auth = $this->authenticate($request);
        if ($auth instanceof JsonResponse) {
            return $auth;
        }

        return response()->json(
            $this->sync->desiredConfigForWorkstation($auth->id),
            200,
            self::NO_STORE,
        );
    }

    public function ack(Request $request): JsonResponse
    {
        if ($this->unsupportedProtocol($request)) {
            return $this->error(
                'Unsupported BrowseHub protocol version.',
                426,
                BrowseHubErrorCode::ProtocolUnsupported->wireCode(),
            );
        }

        $auth = $this->authenticate($request);
        if ($auth instanceof JsonResponse) {
            return $auth;
        }

        /** @var array<string, mixed> $validated */
        $validated = $this->validator->make($request->all(), [
            'profiles' => ['required', 'array', 'max:256'],
            'profiles.*.profile_name' => ['required', 'string', 'regex:/^[a-z0-9-]{1,48}$/'],
            'profiles.*.route_ref' => ['nullable', 'string', 'max:191'],
            'profiles.*.desired_generation' => ['required', 'string', 'max:128'],
            'profiles.*.applied_generation' => ['nullable', 'string', 'max:128'],
            'profiles.*.apply_status' => ['required', 'string', 'max:32'],
            'profiles.*.apply_error' => ['nullable', 'string', 'max:255'],
            'profiles.*.applied_at' => ['nullable', 'string', 'max:64'],
            'profiles.*.extension_version' => ['nullable', 'string', 'max:32'],
        ])->validate();

        /** @var list<array<string, mixed>> $profiles */
        $profiles = is_array($validated['profiles'] ?? null) ? array_values($validated['profiles']) : [];

        try {
            $result = $this->sync->recordAckBatch($auth->id, $profiles);
        } catch (InvalidArgumentException $exception) {
            return $this->error($exception->getMessage(), 422);
        }

        return response()->json($result, 200, self::NO_STORE);
    }

    private function authenticate(Request $request): Workstation|JsonResponse
    {
        $workstation = $this->sync->authenticateWorkstation((string) $request->bearerToken());
        if (! $workstation instanceof Workstation) {
            return $this->error('Unauthorized workstation.', 401);
        }

        if (! $workstation->enabled) {
            return $this->error(
                'Workstation is disabled.',
                403,
                BrowseHubErrorCode::WorkstationDisabled->wireCode(),
            );
        }

        return $workstation;
    }

    private function unsupportedProtocol(Request $request): bool
    {
        $version = $request->header('X-BrowseHub-Protocol');

        return is_string($version) && $version !== '' && $version !== '1';
    }

    private function error(string $message, int $status, ?string $code = null): JsonResponse
    {
        $payload = ['error' => $message];
        if ($code !== null) {
            $payload['code'] = $code;
        }

        return response()->json($payload, $status, self::NO_STORE);
    }
}
