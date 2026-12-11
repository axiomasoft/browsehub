# axiomasoft/browsehub-core

Core Laravel / Packman package for BrowseHub workstation synchronization, bounded task leasing, challenge detection, control outbox broadcasting, and 2-phase artifact storage.

## Installation

Install alongside `axiomasoft/packman` and explicitly load migrations from `BrowseHubSchemaSets::migrationsPath()` in your host application service provider.

## Features

- Zero-peer standalone operation (`DirectProxyProvider`, `StaticConfigProxyProvider`, `FlysystemArtifactStorage`)
- PostgreSQL `FOR UPDATE OF t SKIP LOCKED` task claiming with `TaskLeaseGate` CTE filters and `TaskLifecycleObserver` lock ordering
- Two-phase streaming and S3 multipart artifact storage
- ReDoS-safe `ChallengeProfile` validation and conformance-tested payload guard
- Dual-namespace Centrifugo control outbox (`bh_control_outbox`)
