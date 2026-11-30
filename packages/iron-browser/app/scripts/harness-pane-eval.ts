import type { ControlSocketClientApi } from '../test/e2e/lib/types';

export type HarnessPane = 'portrait' | 'landscape';

export const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

export async function evalPane(ctl: ControlSocketClientApi, tabId: string, pane: HarnessPane, expr: string): Promise<unknown> {
  const res = await ctl.evalJs('JSON.stringify(' + expr + ')', pane, tabId);
  let value: unknown = res.value;
  for (let i = 0; i < 2 && typeof value === 'string'; i += 1) {
    try {
      value = JSON.parse(value);
    } catch {
      break;
    }
  }
  return value;
}
