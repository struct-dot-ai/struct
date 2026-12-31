/** Each mode supplies authentication, transport, offline guides and help for the shared commands. */
import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import type { BundledDoc, BundledObservationGuide } from '../commands/docs.js';

/** A generated API operation, called with the request options the edition builds. */
export type Operation<T> = (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>;

declare const credentialBrand: unique symbol;

/** The credential a command resolves once and passes to every call. Only its edition reads it. */
export interface Credential {
  readonly [credentialBrand]: true;
}

/**
 * What a call reaches, for an edition that checks some routes further before reporting a refusal:
 * `observability` for telemetry, monitors, notification groups and Observation verification, and
 * `keys` for listing, creating and revoking keys. A call without one gets no extra checks.
 */
export type Access = 'observability' | 'keys';

/** The offline docs an edition carries: `struct docs` topics and the Observation guide. */
export interface DocsBundle {
  docs: BundledDoc[];
  observationGuide: BundledObservationGuide;
}

/**
 * The wording that differs between the editions. Every other text of the shared commands is the
 * same in both.
 */
export interface EditionText {
  /** `struct docs`: its description. */
  docsDescription: string;
  /** `struct docs`: the examples after its help. */
  docsExamples: string;
  /** `struct docs list`: the example topics after the table. */
  docsListExamples: string;
  /** `struct monitors`: help text before, and after, the part both editions share. */
  monitorsHelpBefore: string;
  monitorsHelpAfter: string;
  /** `struct monitors firings`: its description, and that of its `--all`. */
  monitorFirings: string;
  monitorFiringsAll: string;
  monitoringScope: 'workspace' | 'installation';
  monitoringCommand: string;
  dashboardAccess: string;
  dashboardVisibility: string;
  syntheticAccess: string;
  /** `struct notification-groups`: its description and help text. */
  groupsDescription: string;
  groupsHelp: string;
  /** `--channel` on `notification-groups create`, and `--add-channel` on `update`. */
  groupChannel: string;
  groupAddChannel: string;
  /** `--repeat` on `notification-groups create`, and on `update`. */
  groupCreateRepeat: string;
  groupUpdateRepeat: string;
  /** `create` given both --file and flags. */
  groupCreateFileOrFlags: string;
  /** `create` without --name or a destination. */
  groupCreateNeeds: string;
  /** `update --repeat` without a destination it applies to. */
  groupUpdateRepeatNeeds: string;
  /** `struct keys`: its description and help text. */
  keysDescription: string;
  keysHelp: string;
  /** `struct keys api create --scope`: the scopes a key may have. */
  apiKeyScopes: string;
  /** Where a key that was not found was looked for, after its id ("" for nowhere in particular). */
  keysScope: string;
  /** `struct observations`: the offline docs lines among its guide examples. */
  observationsOfflineDocs: string;
  /** Descriptions of `struct observations status` and `history`. */
  observationsStatus: string;
  observationsHistory: string;
  /** Where `struct observations show` points for the editing recipe. */
  observationsShowRecipe: string;
  /** The line after `struct observations guide` that names the full offline docs. */
  observationsGuideDocs: string;
}

export interface Edition {
  /** The credential for this command, or an `auth_required` error that says how to sign in. */
  credential(): Promise<Credential>;
  /**
   * Run a generated operation with the credential. A refusal becomes a `CliError` with a stable
   * code (`toCliError`); a rejected credential becomes `auth_required` (exit 4).
   */
  call<T>(operation: Operation<T>, credential: Credential, access?: Access): Promise<T>;
  docs: DocsBundle;
  text: EditionText;
}

let current: Edition | null = null;

/** Set this mode's edition. The entry point calls it once, before registering commands. */
export function useEdition(value: Edition): void {
  current = value;
}

/** The edition the entry point set. */
export function edition(): Edition {
  if (!current) {
    throw new Error('No edition is set: the entry point calls useEdition before any command.');
  }
  return current;
}

/** The credential for this command: resolve it once and pass it to every call. */
export function resolveCredential(): Promise<Credential> {
  return edition().credential();
}
