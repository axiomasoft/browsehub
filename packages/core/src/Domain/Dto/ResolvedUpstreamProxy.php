<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use JsonSerializable;
use LogicException;
use Packman\Attributes\Api;
use SensitiveParameter;

/**
 * Resolved upstream proxy endpoint and credentials for `/config` response assembly.
 */
#[Api(since: '1.0')]
final readonly class ResolvedUpstreamProxy implements JsonSerializable
{
    public function __construct(
        public string $scheme,
        public string $host,
        public int $port,
        #[SensitiveParameter] public ?string $username = null,
        #[SensitiveParameter] private ?string $password = null,
        public int $credentialVersion = 1,
    ) {}

    public function revealPassword(): ?string
    {
        return $this->password;
    }

    /** @return array<string, mixed> */
    public function toWireArray(): array
    {
        $data = [
            'scheme' => $this->scheme,
            'host' => $this->host,
            'port' => $this->port,
            'credential_version' => $this->credentialVersion,
        ];

        if ($this->username !== null) {
            $data['username'] = $this->username;
        }
        if ($this->password !== null) {
            $data['password'] = $this->password;
        }

        return $data;
    }

    /** @return array<string, mixed> */
    public function jsonSerialize(): array
    {
        return $this->__debugInfo();
    }

    /** @param array<string, mixed> $data */
    public function __unserialize(array $data): void
    {
        throw new LogicException('ResolvedUpstreamProxy cannot be reconstructed.');
    }

    /** @return never */
    public function __serialize(): array
    {
        throw new LogicException('ResolvedUpstreamProxy cannot be serialized.');
    }

    /** @return array<string, mixed> */
    public function __debugInfo(): array
    {
        return [
            'scheme' => $this->scheme,
            'host' => $this->host,
            'port' => $this->port,
            'has_username' => $this->username !== null,
            'has_password' => $this->password !== null,
            'credential_version' => $this->credentialVersion,
        ];
    }
}
