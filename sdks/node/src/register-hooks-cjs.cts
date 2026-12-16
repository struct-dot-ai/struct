export const registerImportHook: ((options: { include: string[] }) => void) | undefined = undefined;

export function supportsSyncHooks(): boolean {
  const [major, minor, patch] = process.versions.node.split('.').map((part) => parseInt(part, 10));
  return (
    major >= 26 ||
    (major === 25 && minor >= 1) ||
    (major === 24 && (minor > 11 || (minor === 11 && patch >= 1))) ||
    (major === 22 && (minor > 22 || (minor === 22 && patch >= 3)))
  );
}
