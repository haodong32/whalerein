import acpIcon from '../assets/acp.svg';
import antigravityIcon from '../assets/antigravity.svg';
import codexIcon from '../assets/codex.svg';
import deepseekIcon from '../assets/deepseek.svg';
import opencodeIcon from '../assets/opencode.svg';

/** One product's owner-facing presentation, shared by every Hub window. */
export interface ProductPresentation {
  /** Owner-facing product name used in App Server status and action copy. */
  displayName: string;
  /**
   * Product mark rendered on its source row. `null` leaves the icon slot empty
   * for products the window does not know.
   */
  icon: {
    src: string;
    alt: string;
    width: number;
    height: number;
    /** Extra class for appearance-specific treatment (dark-mode filters). */
    className?: string;
  } | null;
  /** The product ships a WhaleRein App Server, so its rows offer its actions. */
  appServer: boolean;
}

/**
 * First-class Antigravity mark, and the neutral mark shared by every other
 * agent that speaks ACP through a user-configured `acp-agents.json` entry.
 */
const ANTIGRAVITY_ICON: NonNullable<ProductPresentation['icon']> = {
  src: antigravityIcon,
  alt: 'Antigravity',
  width: 26,
  height: 26
};

const ACP_ICON: NonNullable<ProductPresentation['icon']> = {
  src: acpIcon,
  alt: 'ACP',
  width: 26,
  height: 26
};

const PRODUCTS: Readonly<Record<string, ProductPresentation>> = {
  codex: {
    displayName: 'Codex',
    icon: { src: codexIcon, alt: 'OpenAI Codex', width: 26, height: 26, className: 'codex-icon' },
    appServer: false
  },
  dsh: {
    displayName: 'DSH',
    icon: { src: deepseekIcon, alt: 'DeepSeek', width: 26, height: 22 },
    appServer: true
  },
  opencode: {
    displayName: 'OpenCode',
    icon: {
      src: opencodeIcon,
      alt: 'OpenCode',
      width: 21,
      height: 26,
      className: 'opencode-icon'
    },
    appServer: true
  },
  acp: {
    displayName: 'ACP',
    icon: ANTIGRAVITY_ICON,
    appServer: false
  }
};

/** Product keys are backend identifiers and are compared case-insensitively. */
function productKey(product: string): string {
  return product.trim().toLowerCase();
}

/**
 * Row facts that identify which agent of a multi-agent product is shown. ACP
 * is one product key shared by the first-class Antigravity agent and every
 * custom agent, so the row itself decides the mark.
 */
export interface ProductIconContext {
  label?: string | null;
  profile?: string | null;
}

function mentionsAntigravity({ label, profile }: ProductIconContext): boolean {
  return [label, profile].some((value) => value?.toLowerCase().includes('antigravity'));
}

/**
 * Product mark for one agent row. Custom ACP agents must never wear the
 * Antigravity mark, so `acp` rows fall back to the neutral mark unless their
 * own label or profile names Antigravity. Every other product keeps its
 * single presentation mark.
 */
export function productIcon(
  product: string,
  context: ProductIconContext = {}
): ProductPresentation['icon'] {
  const presentation = productPresentation(product);
  if (!presentation) return null;
  if (productKey(product) !== 'acp') return presentation.icon;
  return mentionsAntigravity(context) ? ANTIGRAVITY_ICON : ACP_ICON;
}

export function productPresentation(product: string): ProductPresentation | null {
  return PRODUCTS[productKey(product)] ?? null;
}

/** Owner-facing product name; unknown products keep the backend's own label. */
export function productDisplayName(product: string): string {
  return productPresentation(product)?.displayName ?? product;
}

/**
 * Whether the product's rows carry a WhaleRein App Server. Only those rows get
 * plugin setup/update/restart actions and the offline discovery nuance.
 */
export function supportsAppServer(product: string): boolean {
  return productPresentation(product)?.appServer ?? false;
}

/** App Server products with their own bundled plugin install command. */
export type AppServerProductKey = 'dsh' | 'opencode';

export function appServerProductKey(product: string): AppServerProductKey | null {
  const key = productKey(product);
  return key === 'dsh' || key === 'opencode' ? key : null;
}

/**
 * Owner-facing instruction after a bundled App Server install or update. DSH
 * keeps its established profile wording; other products name themselves.
 */
export function appServerRestartToast(product: string): string {
  if (productKey(product) === 'dsh') {
    return 'Quit and reopen this DSH profile to finish setup.';
  }
  return `Quit and reopen ${productDisplayName(product)} to finish setup.`;
}

/** Confirmation copy shown before removing a bundled App Server plugin. */
export function appServerUninstallConfirm(
  product: string,
  label: string
): { title: string; message: string } {
  if (productKey(product) === 'opencode') {
    return {
      title: 'Uninstall OpenCode plugin?',
      message:
        'This removes the global WhaleRein plugin shared by all OpenCode workspaces and turns off remote control for them.'
    };
  }
  const name = productDisplayName(product);
  return {
    title: `Uninstall ${name} plugin?`,
    message: `This removes the WhaleRein plugin from ${label} and turns off remote control for this profile.`
  };
}

/** Owner-facing instruction when a live process was running during uninstall. */
export function appServerUninstallRestartToast(product: string): string {
  if (productKey(product) === 'dsh') {
    return 'Quit and reopen this DSH profile to finish removing the plugin.';
  }
  return `Quit and reopen ${productDisplayName(product)} to finish removing the plugin.`;
}
