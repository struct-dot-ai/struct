import type { Monitor } from '../models';

type DeliveryEntry = NonNullable<Monitor['deliveryConfigs']>[number];
export type DispatchConfig = Pick<DeliveryEntry, 'type'> & { id: string };

export type SavedDelivery<
  E extends DeliveryEntry = DeliveryEntry,
  R extends DispatchConfig = DispatchConfig,
> = {
  rows: { row: R; entry: E }[];
  hidden: E[];
};

export function readDelivery<E extends DeliveryEntry, R extends DispatchConfig>(
  entries: readonly E[],
  toRow: (entry: E, index: number) => R
): SavedDelivery<E, R> {
  return {
    rows: entries
      .filter((entry) => entry.type !== 'mcp_only')
      .map((entry, index) => ({ row: toRow(entry, index), entry })),
    hidden: entries.filter((entry) => entry.type === 'mcp_only'),
  };
}

export function savedDeliveryFrom(entries: readonly DeliveryEntry[]): SavedDelivery {
  return readDelivery(entries, ({ type }, index) => ({ id: String(index), type }));
}

export function deliveryUpdate<E extends DeliveryEntry, R extends DispatchConfig>(
  rows: readonly R[],
  saved: SavedDelivery<E, R>,
  serialize?: (row: R, read?: { row: R; entry: E }) => Record<string, unknown>
): Record<string, unknown>[] | undefined {
  if (
    rows.length === saved.rows.length &&
    rows.every((row, index) => row === saved.rows[index].row)
  ) {
    return undefined;
  }
  const savedById = new Map(saved.rows.map((item) => [item.row.id, item]));
  return [
    ...rows.map((row) => {
      const read = savedById.get(row.id);
      if (serialize) return serialize(row, read);
      if (!read) throw new Error('Unknown monitor channel');
      return { ...read.entry };
    }),
    ...saved.hidden.map((entry) => ({ ...entry })),
  ];
}
