import { toast } from 'sonner';

export async function copyText(value: string) {
  try {
    await navigator.clipboard.writeText(value);
    toast.success('Copied');
  } catch {
    toast.error('Could not copy to clipboard');
  }
}
