import { describe, expect, test } from 'bun:test';
import { echoesOfInputReplay, INPUT_OP, planInputReplay } from '../src/shared/input-replay-plan';

describe('planInputReplay', () => {
  test('an equal value needs no input', () => {
    expect(planInputReplay('abc', { value: 'abc', inputOp: INPUT_OP.insertText, insertedText: 'c' })).toEqual([]);
  });

  test('an appended insertion types only the inserted text', () => {
    const steps = planInputReplay('ab', { value: 'abc', inputOp: INPUT_OP.insertText, insertedText: 'c' });
    expect(steps).toEqual([{ kind: 'text', text: 'c' }]);
    expect(echoesOfInputReplay(steps)).toEqual({ keys: [], texts: ['c'] });
  });

  test('a single trailing deletion presses only Backspace, a forward deletion only Delete', () => {
    expect(echoesOfInputReplay(planInputReplay('abc', { value: 'ab', inputOp: INPUT_OP.deleteBackward }))).toEqual({
      keys: ['Backspace'],
      texts: [],
    });
    expect(echoesOfInputReplay(planInputReplay('abc', { value: 'bc', inputOp: INPUT_OP.deleteForward }))).toEqual({
      keys: ['Delete'],
      texts: [],
    });
  });

  test('a diverged value is replaced by select-all then the full value, or Backspace when empty', () => {
    expect(echoesOfInputReplay(planInputReplay('xyz', { value: 'abc', inputOp: INPUT_OP.insertText, insertedText: 'c' }))).toEqual({
      keys: ['control+a'],
      texts: ['abc'],
    });
    expect(echoesOfInputReplay(planInputReplay('xyz', { value: '' }))).toEqual({ keys: ['control+a', 'Backspace'], texts: [] });
  });
});
