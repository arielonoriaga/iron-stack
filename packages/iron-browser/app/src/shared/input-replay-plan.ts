import { replayKeyId } from './replay-echo-expectations';

export const INPUT_OP = {
  insertText: 'insertText',
  deleteBackward: 'deleteContentBackward',
  deleteForward: 'deleteContentForward',
} as const;

export const INPUT_REPLAY_STEP = { text: 'text', key: 'key' } as const;

export type InputReplayStep =
  | { readonly kind: typeof INPUT_REPLAY_STEP.text; readonly text: string }
  | { readonly kind: typeof INPUT_REPLAY_STEP.key; readonly key: string; readonly modifiers: readonly string[] };

export interface InputReplayTarget {
  readonly value: string;
  readonly inputOp?: string;
  readonly insertedText?: string;
}

const typeText = (text: string): InputReplayStep => ({ kind: INPUT_REPLAY_STEP.text, text });
const pressKey = (key: string, modifiers: readonly string[] = []): InputReplayStep => ({
  kind: INPUT_REPLAY_STEP.key,
  key,
  modifiers,
});

export function planInputReplay(currentValue: string, target: InputReplayTarget): readonly InputReplayStep[] {
  if (currentValue === target.value) return [];
  if (target.inputOp === INPUT_OP.insertText && target.insertedText && currentValue + target.insertedText === target.value) {
    return [typeText(target.insertedText)];
  }
  if (
    target.inputOp === INPUT_OP.deleteBackward &&
    currentValue.length === target.value.length + 1 &&
    currentValue.startsWith(target.value)
  ) {
    return [pressKey('Backspace')];
  }
  if (target.inputOp === INPUT_OP.deleteForward) return [pressKey('Delete')];
  return [pressKey('a', ['control']), target.value.length === 0 ? pressKey('Backspace') : typeText(target.value)];
}

export function echoesOfInputReplay(steps: readonly InputReplayStep[]): { keys: string[]; texts: string[] } {
  return {
    keys: steps.flatMap((s) => (s.kind === INPUT_REPLAY_STEP.key ? [replayKeyId(s.key, s.modifiers)] : [])),
    texts: steps.flatMap((s) => (s.kind === INPUT_REPLAY_STEP.text ? [s.text] : [])),
  };
}
