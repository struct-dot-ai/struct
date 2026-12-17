export interface Candidate {
  observationId: string;
  moduleId: string;
  definitionId: string;
  source: string;
  runtime: string;
}

export interface Finding {
  status: 'compatible' | 'incompatible' | 'unknown' | 'unsupported';
  reason: string;
  file?: string;
  line?: number;
  parameters?: string[];
  parametersTruncated?: boolean;
  fileOmitted?: boolean;
  sdkVersion?: string;
}

// A function can have thousands of parameters and be shared by every Observation.
// Apply limits only to the evidence we repeat, never to the adapter's matching inputs.
export function diagnosticLocation(
  file?: string,
  names?: readonly (string | null)[],
  truncated = false
) {
  const location =
    file && Buffer.byteLength(JSON.stringify(file)) > 512
      ? { file: undefined, fileOmitted: true }
      : { file };
  if (!names) return location;
  const parameters: string[] = [];
  let bytes = 2; // brackets
  for (const name of names) {
    if (name === null) continue;
    if (parameters.length === 12 || name.length > 256) {
      truncated = true;
      break;
    }
    bytes += Buffer.byteLength(JSON.stringify(name)) + Number(parameters.length > 0);
    if (bytes > 256) {
      truncated = true;
      break;
    }
    // Parser identifiers can be V8 slices backed by an entire source module.
    // Detach the few retained names, preserving the exact UTF-16 code units.
    parameters.push(Buffer.from(name, 'utf16le').toString('utf16le'));
  }
  return { ...location, parameters, ...(truncated ? { parametersTruncated: true } : {}) };
}
