import { PLOT_OPTIONS, VEGA_LITE_SCHEMA, withoutOwnConfig } from 'struct-web-ui/redesign/plot';
import type { PlotProps } from 'struct-web-ui/redesign/RangeChart';
import { expressionFunction, loader } from 'vega';
import embed, { type VisualizationSpec } from 'vega-embed';
import type { Config } from 'vega-lite';

expressionFunction('hypot', Math.hypot);
expressionFunction('datetime', (...args: unknown[]) => Reflect.construct(Date, args) as Date);

const local = loader();
local.http = () => Promise.reject(new Error('Remote data loading is disabled'));

export function drawPlot(target: HTMLDivElement, spec: PlotProps['spec'], config: Config) {
  return embed(
    target,
    { $schema: VEGA_LITE_SCHEMA, ...withoutOwnConfig(spec) } as VisualizationSpec,
    { ...PLOT_OPTIONS, mode: 'vega-lite', loader: local, config }
  );
}
