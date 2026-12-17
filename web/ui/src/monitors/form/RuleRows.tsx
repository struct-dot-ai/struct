import type { ReactNode } from 'react';
import type { Severity } from './monitorFormModel';
import { SEVERITIES } from './monitorFormModel';
import { SEVERITY_WORDS } from '../shared/severity';
import { SeverityMark } from '../shared/SeverityMark';
import {
  cadenceChoices,
  clearChoices,
  comparatorChoices,
  holdChoices,
  noDataChoices,
  noDataWords,
  windowChoices,
  type Comparator,
  type NoDataSetting,
} from './form-fields';
import { ChoiceMenu, FieldInput, FieldRow, WasNote } from './FormControls';

/** What "was …" says beside each field; empty for a field that has not changed. */
export type WasReadings = Partial<
  Record<
    | 'measure'
    | 'value'
    | 'op'
    | 'hold'
    | 'every'
    | 'win'
    | 'each'
    | 'clear'
    | 'nodata'
    | 'sev'
    | 'groups'
    | 'name'
    | 'desc',
    string
  >
>;

/** A field the form can change, or the text of one it can only show. */
export type Editable<Value> = { value: Value; onChange: (value: Value) => void } | { text: string };

function isText<Value>(field: Editable<Value>): field is { text: string } {
  return 'text' in field;
}

/** What each menu read when the form opened: offered still after another value is picked. */
export type OpenedRule = Partial<{
  op: Comparator;
  hold: number;
  every: number;
  win: number;
  clear: number;
  nodata: NoDataSetting;
}>;

/**
 * The rule in full: fires when it is above or below a limit, for how long, checking how
 * often; how far back it looks; for each what; when it clears; what happens when data stops; and
 * the severity.
 */
export function RuleRows({
  threshold,
  limitText,
  limitError = null,
  onLimitText,
  unit,
  hold,
  every,
  window,
  forEach,
  clear,
  noData,
  severity,
  onSeverity,
  was,
  opened = {},
}: {
  /** The comparison; `{ text }` when the rule has no single limit (a fixed rule, an anomaly). */
  threshold: Editable<Comparator>;
  limitText: string;
  /** Why the limit as typed can't be saved (blank, not a number); null while it can. */
  limitError?: string | null;
  onLimitText: (text: string) => void;
  unit: string;
  /** `{ text }` when the hold is fixed (each new row has none). */
  hold: Editable<number>;
  every: Editable<number>;
  window: Editable<number>;
  forEach: Editable<string> & { choices?: ReadonlyArray<{ value: string; label: string }> };
  clear: { value: number; onChange: (seconds: number) => void; word: string };
  noData: { value: NoDataSetting; onChange: (setting: NoDataSetting) => void } | null;
  severity: Severity;
  onSeverity: (severity: Severity) => void;
  was: WasReadings;
  opened?: OpenedRule;
}) {
  const noDataOptions = noData ? noDataChoices(noData.value, opened.nodata) : [];
  const noDataValue = noData
    ? (noDataOptions.find((option) => option.label === noDataWords(noData.value))?.value ?? '')
    : '';
  return (
    <>
      <FieldRow label="Fires when">
        {isText(threshold) ? (
          <span className="text-ink min-w-0 break-words">{threshold.text}</span>
        ) : (
          <>
            <span className="text-ink-mid">it is</span>
            <ChoiceMenu
              label="Fires when it is"
              value={threshold.value}
              choices={comparatorChoices(threshold.value, opened.op)}
              onChange={threshold.onChange}
            />
            <WasNote was={was.op} />
            <FieldInput
              aria-label="Limit"
              inputMode="decimal"
              value={limitText}
              aria-invalid={limitError ? true : undefined}
              onChange={(event) => onLimitText(event.target.value)}
              className="w-24 tabular-nums"
            />
            {unit ? <span className="text-ink-mid">{unit}</span> : null}
            <WasNote was={was.value} />
            {limitError ? (
              <p role="alert" className="text-status m-0 w-full text-[12px]">
                {limitError}
              </p>
            ) : null}
          </>
        )}
        <span className="text-ink-mid">for</span>
        {isText(hold) ? (
          <span>{hold.text}</span>
        ) : (
          <ChoiceMenu
            label="For"
            value={String(hold.value)}
            choices={holdChoices(hold.value, opened.hold)}
            onChange={(value) => hold.onChange(Number(value))}
          />
        )}
        <WasNote was={was.hold} />
        <span className="text-ink-mid">checking every</span>
        {isText(every) ? (
          <span>{every.text}</span>
        ) : (
          <ChoiceMenu
            label="Checking every"
            value={String(every.value)}
            choices={cadenceChoices(every.value, opened.every)}
            onChange={(value) => every.onChange(Number(value))}
          />
        )}
        <WasNote was={was.every} />
      </FieldRow>
      <FieldRow label="Looks at">
        <span className="text-ink-mid">the last</span>
        {isText(window) ? (
          <span>{window.text}</span>
        ) : (
          <ChoiceMenu
            label="Looks at the last"
            value={String(window.value)}
            choices={windowChoices(window.value, opened.win)}
            onChange={(value) => window.onChange(Number(value))}
          />
        )}
        <WasNote was={was.win} />
      </FieldRow>
      <FieldRow label="For each">
        {isText(forEach) || !forEach.choices ? (
          <span className="min-w-0 break-words">
            {isText(forEach)
              ? forEach.text
              : forEach.choices?.find((c) => c.value === forEach.value)?.label}
          </span>
        ) : (
          <ChoiceMenu
            label="For each"
            value={forEach.value}
            choices={forEach.choices}
            onChange={forEach.onChange}
          />
        )}
        <WasNote was={was.each} />
      </FieldRow>
      <FieldRow label="Clears after">
        <ChoiceMenu
          label="Clears after"
          value={String(clear.value)}
          choices={clearChoices(clear.value, opened.clear)}
          onChange={(value) => clear.onChange(Number(value))}
        />
        <span className="text-ink-mid">{clear.word}</span>
        <WasNote was={was.clear} />
      </FieldRow>
      {noData ? (
        <FieldRow label="If data stops">
          <ChoiceMenu
            label="If data stops"
            value={noDataValue}
            choices={noDataOptions}
            onChange={(value) => {
              const option = noDataOptions.find((item) => item.value === value);
              if (option) {
                noData.onChange(option.setting);
              }
            }}
          />
          <WasNote was={was.nodata} />
        </FieldRow>
      ) : null}
      <FieldRow label="Severity">
        <ChoiceMenu
          label="Severity"
          value={severity}
          choices={SEVERITIES.map((value) => ({ value, label: SEVERITY_WORDS[value] }))}
          onChange={onSeverity}
          leading={<SeverityMark severity={severity} />}
        />
        <WasNote was={was.sev} />
      </FieldRow>
    </>
  );
}

/** Name (unique), Description and "Reads as": the sentence the monitor's page will show. */
export function IdentityRows({
  name,
  namePlaceholder,
  onName,
  nameError,
  description,
  onDescription,
  readsAs,
  was,
}: {
  name: string;
  /** The name it saves with when the field is left empty. */
  namePlaceholder?: string;
  onName: (name: string) => void;
  nameError: string | null;
  description: string;
  onDescription: (description: string) => void;
  readsAs: ReactNode;
  was: WasReadings;
}) {
  return (
    <>
      <FieldRow label="Name">
        <FieldInput
          aria-label="Name"
          value={name}
          placeholder={namePlaceholder}
          maxLength={255}
          aria-invalid={nameError ? true : undefined}
          onChange={(event) => onName(event.target.value)}
          className="w-full max-w-[420px]"
        />
        <WasNote was={was.name} />
        {nameError ? (
          <p role="alert" className="text-status m-0 w-full text-[12px]">
            {nameError}
          </p>
        ) : null}
      </FieldRow>
      <FieldRow label="Description">
        <FieldInput
          aria-label="Description"
          value={description}
          maxLength={2000}
          onChange={(event) => onDescription(event.target.value)}
          className="w-full max-w-[420px]"
        />
        <WasNote was={was.desc} />
      </FieldRow>
      <FieldRow label="Reads as">
        <span className="text-ink min-w-0 break-words">{readsAs}</span>
      </FieldRow>
    </>
  );
}
