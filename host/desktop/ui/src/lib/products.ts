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
  }
};

/** Product keys are backend identifiers and are compared case-insensitively. */
function productKey(product: string): string {
  return product.trim().toLowerCase();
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
