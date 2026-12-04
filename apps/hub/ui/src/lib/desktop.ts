import { toast } from '@whalerein/ui';

export async function copyText(value: string, label: string) {
  try {
    await navigator.clipboard.writeText(value);
    toast.success(`${label} copied`);
  } catch {
    toast.error(`Could not copy ${label.toLowerCase()}`);
  }
}

export function liveDeviceImpact(count: number): string {
  if (count === 0) return '';
  return count === 1
    ? ' 1 connected device will disconnect.'
    : ` ${count} connected devices will disconnect.`;
}
