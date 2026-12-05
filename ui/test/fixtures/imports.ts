// Browser probe for the published package name and style entry. It intentionally
// uses `@whalerein/ui` rather than a workspace path or a private alias.
import '@whalerein/ui/styles.css';
import * as ui from '@whalerein/ui';

const probe = {
  exports: Object.keys(ui).sort(),
  hasStyle: Boolean(getComputedStyle(document.documentElement).getPropertyValue('--wr-canvas')),
  theme: document.documentElement.dataset.theme ?? 'system'
};

(document.getElementById('probe') as HTMLElement).dataset.probe = JSON.stringify(probe);
(window as unknown as { __wrUiProbe: typeof probe }).__wrUiProbe = probe;
