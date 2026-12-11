<?php

declare(strict_types=1);

namespace BrowseHub\Domain\Dto;

use InvalidArgumentException;
use Packman\Attributes\Api;

/**
 * Single marker rule inside a {@see ChallengeProfile}.
 */
#[Api(since: '1.0')]
final readonly class ChallengeMarker
{
    /**
     * @param  list<int>|null  $values
     */
    public function __construct(
        public string $type,
        public ?string $value = null,
        public ?string $name = null,
        public ?array $values = null,
    ) {
        if (trim($type) === '') {
            throw new InvalidArgumentException('ChallengeMarker type must be non-empty.');
        }
    }

    /** @param array<array-key, mixed> $raw */
    public static function fromArray(array $raw): self
    {
        $type = is_string($raw['type'] ?? null) ? $raw['type'] : '';
        $value = is_string($raw['value'] ?? null) ? $raw['value'] : null;
        $name = is_string($raw['name'] ?? null) ? $raw['name'] : null;
        $values = null;

        if (is_array($raw['values'] ?? null)) {
            $values = [];
            foreach ($raw['values'] as $code) {
                if (! is_int($code)) {
                    throw new InvalidArgumentException('ChallengeMarker values must be integers.');
                }
                $values[] = $code;
            }
        }

        return new self(
            type: $type,
            value: $value,
            name: $name,
            values: $values,
        );
    }

    /** @return array<string, mixed> */
    public function toArray(): array
    {
        $data = ['type' => $this->type];
        if ($this->value !== null) {
            $data['value'] = $this->value;
        }
        if ($this->name !== null) {
            $data['name'] = $this->name;
        }
        if ($this->values !== null) {
            $data['values'] = $this->values;
        }

        return $data;
    }
}
