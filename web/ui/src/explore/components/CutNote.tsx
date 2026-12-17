/** Says that a value was cut to its first characters, when the read returned `originalLength`. */
export function CutNote({ originalLength, shown }: { originalLength?: number; shown: number }) {
  if (originalLength === undefined) {
    return null;
  }
  return (
    <p className="text-muted-foreground mt-1 text-[11px]">
      Showing the first {shown.toLocaleString()} of {originalLength.toLocaleString()} characters.
    </p>
  );
}
