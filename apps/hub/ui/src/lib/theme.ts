export type ThemePreference = 'system' | 'light' | 'dark';

const STORAGE_KEY = 'whalerein-hub.theme';

export function readTheme(): ThemePreference {
  if (typeof localStorage === 'undefined') return 'system';
  try {
    const value = localStorage.getItem(STORAGE_KEY);
    return value === 'light' || value === 'dark' ? value : 'system';
  } catch {
    return 'system';
  }
}

export function applyTheme(preference: ThemePreference): void {
  if (preference === 'system') {
    delete document.documentElement.dataset.theme;
  } else {
    document.documentElement.dataset.theme = preference;
  }
  try {
    if (preference === 'system') localStorage.removeItem(STORAGE_KEY);
    else localStorage.setItem(STORAGE_KEY, preference);
  } catch {
    // Storage can be unavailable in a hardened WebView; the current window still updates.
  }
}

export function applyStoredTheme(): ThemePreference {
  const preference = readTheme();
  applyTheme(preference);
  return preference;
}

export function nextTheme(preference: ThemePreference): ThemePreference {
  if (preference === 'system') return 'light';
  if (preference === 'light') return 'dark';
  return 'system';
}

export function themeLabel(preference: ThemePreference): string {
  if (preference === 'system') return 'System';
  if (preference === 'light') return 'Light';
  return 'Dark';
}
