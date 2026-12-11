<?php

declare(strict_types=1);

namespace BrowseHub\Panels;

use BrowseHub\Contracts\Authorization\Authorizer;
use BrowseHub\Contracts\Authorization\TenantContextResolver;
use Override;
use Packman\Attributes\Spi;
use Packman\Attributes\SpiKind;
use Packman\Panels\Contracts\Registry\PanelProvider;
use Packman\Panels\Data\Admission\PanelAccess;
use Packman\Panels\Data\Panel\PanelContext;
use Packman\Panels\Data\Panel\PanelDescriptor;
use Packman\Panels\Data\Panel\PanelReference;
use Throwable;

/**
 * Headless Packman panel provider descriptor and authorization bridge for BrowseHub workstation panels.
 */
#[Spi(kind: SpiKind::Call, since: '1.0')]
final readonly class BrowseHubPanelProvider implements PanelProvider
{
    /** @var array<string, string> */
    private const array ACTION_PERMISSIONS = [
        'view' => 'workstation.view',
        'create' => 'workstation.create',
        'update' => 'workstation.update',
    ];

    public function __construct(
        private ?Authorizer $authorizer = null,
        private ?TenantContextResolver $tenants = null,
    ) {}

    #[Override]
    public function descriptor(): PanelDescriptor
    {
        return new PanelDescriptor(
            version: 'panel/1',
            key: 'browsehub',
            owningModule: 'axiomasoft/browsehub-core',
            requiredCapability: null,
            supportedActions: array_keys(self::ACTION_PERMISSIONS),
            label: 'BrowseHub Workstations',
        );
    }

    #[Override]
    public function access(PanelContext $context, PanelReference $panel): PanelAccess
    {
        if ($context->actorKind === 'guest') {
            return PanelAccess::deny('unauthenticated_actor');
        }

        if ($this->authorizer === null) {
            return new PanelAccess(
                view: true,
                actions: array_keys(self::ACTION_PERMISSIONS),
                reason: null,
            );
        }

        $this->tenants?->resolveTenantKey();
        $permitted = [];

        foreach (self::ACTION_PERMISSIONS as $action => $ability) {
            try {
                $this->authorizer->authorize($context->actorKind, $context->actorId ?? 'system', $ability, $panel->panelId);
                $permitted[] = $action;
            } catch (Throwable) {
                continue;
            }
        }

        if (! in_array('view', $permitted, true)) {
            return PanelAccess::deny('authorization_denied');
        }

        return new PanelAccess(
            view: true,
            actions: $permitted,
            reason: null,
        );
    }
}
