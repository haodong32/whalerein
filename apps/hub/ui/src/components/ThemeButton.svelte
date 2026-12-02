<script lang="ts">
  import { Button } from '@whalerein/ui';
  import { applyTheme, nextTheme, readTheme, themeLabel } from '../lib/theme';

  let preference = $state(readTheme());
  let label = $derived(themeLabel(preference));

  function cycle() {
    preference = nextTheme(preference);
    applyTheme(preference);
  }
</script>

<Button
  variant="ghost"
  size="sm"
  onclick={cycle}
  aria-label={`Theme: ${label}. Activate to change appearance.`}
>
  Theme: {label}
</Button>
