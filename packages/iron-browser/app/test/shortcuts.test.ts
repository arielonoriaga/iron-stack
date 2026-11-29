import { beforeEach, describe, expect, mock, test } from 'bun:test';
import { EventEmitter } from 'node:events';

class StubWebContents extends EventEmitter {
  send(): void {}
  focus(): void {}
  isDestroyed(): boolean {
    return false;
  }
}

mock.module('electron', () => ({
  app: {
    getAppPath: () => '/app',
    getPath: () => '/tmp/iron-browser-test',
    setPath: () => {},
    getAppMetrics: () => [],
    commandLine: { appendSwitch: () => {} },
    whenReady: () => new Promise(() => {}),
    on: () => {},
    quit: () => {},
    exit: () => {},
  },
  BrowserWindow: class extends EventEmitter {},
  WebContentsView: class {
    webContents = new StubWebContents();
  },
  ipcMain: { handle: () => {}, on: () => {} },
  clipboard: { writeText: () => {} },
  Menu: { buildFromTemplate: () => ({ popup: () => {} }) },
  screen: { getDisplayMatching: () => ({ scaleFactor: 1 }), getAllDisplays: () => [] },
  session: { defaultSession: {}, fromPartition: () => ({}) },
}));

const { dispatchGlobalShortcut, dispatchAppCommand } = await import('../src/main/index');
type ShortcutTarget = Parameters<typeof dispatchGlobalShortcut>[1];

interface FakeState {
  tabs: Array<{ id: string; loading: boolean }>;
  activeTabId: string;
  dockOpen: boolean;
  railCollapsed: boolean;
}

let calls: string[];
let sent: string[];
let state: FakeState;
let findOpen: boolean;
let fullScreen: boolean;

function record(name: string) {
  return (...args: unknown[]) => {
    calls.push(args.length ? `${name}(${args.map((a) => JSON.stringify(a)).join(',')})` : name);
    return state;
  };
}

function makeTarget(): ShortcutTarget {
  const tabManager = {
    getShellState: () => state,
    setRailCollapsed: record('setRailCollapsed'),
    toggleDualMode: record('toggleDualMode'),
    toggleMirror: record('toggleMirror'),
    createTab: record('createTab'),
    reopenClosedTab: record('reopenClosedTab'),
    getActiveTab: () => ({ id: state.activeTabId }),
    selectTab: record('selectTab'),
    closeTab: record('closeTab'),
    setDockOpen: record('setDockOpen'),
    reload: async () => {
      calls.push('reload');
    },
    reloadTab: async (opts?: unknown) => {
      calls.push(`reloadTab(${JSON.stringify(opts)})`);
    },
    stopLoading: record('stopLoading'),
    goBack: record('goBack'),
    goForward: record('goForward'),
    findNextMatch: record('findNextMatch'),
    toggleAgentDock: record('toggleAgentDock'),
    zoomIn: record('zoomIn'),
    zoomOut: record('zoomOut'),
    zoomReset: record('zoomReset'),
    isFindOpen: () => findOpen,
    closeFindBar: record('closeFindBar'),
  };
  const mainWindow = {
    webContents: {
      focus: () => calls.push('focusShell'),
      send: (channel: string) => sent.push(channel),
    },
    isFullScreen: () => fullScreen,
    setFullScreen: (value: boolean) => {
      fullScreen = value;
      calls.push(`setFullScreen(${value})`);
    },
  };
  return { tabManager, mainWindow } as unknown as ShortcutTarget;
}

function press(
  overrides: Partial<Electron.Input>,
  inputSource?: ShortcutTarget['inputSource'],
): boolean {
  return dispatchGlobalShortcut(
    {
      type: 'keyDown',
      key: '',
      code: '',
      isAutoRepeat: false,
      isComposing: false,
      shift: false,
      control: false,
      alt: false,
      meta: false,
      location: 0,
      modifiers: [],
      ...overrides,
    } as Electron.Input,
    { ...makeTarget(), inputSource },
  );
}

beforeEach(() => {
  calls = [];
  sent = [];
  findOpen = false;
  fullScreen = false;
  state = {
    tabs: [
      { id: 'a', loading: false },
      { id: 'b', loading: false },
      { id: 'c', loading: false },
    ],
    activeTabId: 'a',
    dockOpen: false,
    railCollapsed: false,
  };
});

describe('DevTools shortcuts', () => {
  test('F12 toggles the DevTools dock and never the agent dock', () => {
    expect(press({ key: 'F12' })).toBe(true);
    expect(calls).toEqual(['setDockOpen(true)']);
    state.dockOpen = true;
    calls = [];
    expect(press({ key: 'F12' })).toBe(true);
    expect(calls).toEqual(['setDockOpen(false)']);
  });

  test('Ctrl+Shift+I and Cmd+Shift+I toggle the DevTools dock', () => {
    expect(press({ control: true, shift: true, key: 'I' })).toBe(true);
    expect(press({ meta: true, shift: true, key: 'i' })).toBe(true);
    expect(calls).toEqual(['setDockOpen(true)', 'setDockOpen(true)']);
  });

  test('Ctrl+Shift+J opens DevTools without closing an open dock', () => {
    state.dockOpen = true;
    expect(press({ control: true, shift: true, key: 'J' })).toBe(true);
    expect(calls).toEqual(['setDockOpen(true)']);
  });

  test('Ctrl+` is the only agent dock shortcut', () => {
    expect(press({ control: true, key: '`', code: 'Backquote' })).toBe(true);
    expect(calls).toEqual(['toggleAgentDock']);
  });
});

describe('tab switching', () => {
  test('Ctrl+Tab and Ctrl+PageDown select the next tab and wrap', () => {
    state.activeTabId = 'c';
    expect(press({ control: true, key: 'Tab' })).toBe(true);
    expect(press({ control: true, key: 'PageDown' })).toBe(true);
    expect(calls).toEqual(['selectTab("a")', 'selectTab("a")']);
  });

  test('Ctrl+Shift+Tab and Ctrl+PageUp select the previous tab and wrap', () => {
    expect(press({ control: true, shift: true, key: 'Tab' })).toBe(true);
    expect(press({ control: true, key: 'PageUp' })).toBe(true);
    expect(calls).toEqual(['selectTab("c")', 'selectTab("c")']);
  });

  test('Ctrl+1..8 select tab N, Ctrl+9 selects the last tab, missing N is swallowed', () => {
    expect(press({ control: true, key: '2', code: 'Digit2' })).toBe(true);
    expect(press({ meta: true, key: '1', code: 'Digit1' })).toBe(true);
    expect(press({ control: true, key: '9', code: 'Digit9' })).toBe(true);
    expect(press({ control: true, key: '8', code: 'Digit8' })).toBe(true);
    expect(calls).toEqual(['selectTab("b")', 'selectTab("a")', 'selectTab("c")']);
  });

  test('Ctrl+digit matches the physical key so AZERTY layouts select tabs', () => {
    expect(press({ control: true, key: '&', code: 'Digit1' })).toBe(true);
    expect(press({ control: true, key: 'é', code: 'Digit2' })).toBe(true);
    expect(calls).toEqual(['selectTab("a")', 'selectTab("b")']);
  });

  test('Ctrl+Numpad digits do not select tabs', () => {
    expect(press({ control: true, key: '1', code: 'Numpad1' })).toBe(false);
    expect(calls).toEqual([]);
  });

  test('Ctrl+0 still resets zoom rather than selecting a tab', () => {
    expect(press({ control: true, key: '0' })).toBe(true);
    expect(calls).toEqual(['zoomReset']);
  });
});

describe('history navigation', () => {
  test('Alt+Left / Alt+Right go back / forward', () => {
    expect(press({ alt: true, key: 'ArrowLeft' })).toBe(true);
    expect(press({ alt: true, key: 'ArrowRight' })).toBe(true);
    expect(calls).toEqual(['goBack', 'goForward']);
  });

  test('Cmd+[ / Cmd+] go back / forward', () => {
    expect(press({ meta: true, key: '[' })).toBe(true);
    expect(press({ meta: true, key: ']' })).toBe(true);
    expect(calls).toEqual(['goBack', 'goForward']);
  });

  test('Ctrl+Alt+Left is not history navigation', () => {
    expect(press({ control: true, alt: true, key: 'ArrowLeft' })).toBe(false);
    expect(calls).toEqual([]);
  });

  test('mouse back/forward app-commands navigate history', () => {
    const target = makeTarget().tabManager as never;
    expect(dispatchAppCommand('browser-backward', target)).toBe(true);
    expect(dispatchAppCommand('browser-forward', target)).toBe(true);
    expect(dispatchAppCommand('media-play-pause', target)).toBe(false);
    expect(dispatchAppCommand('browser-backward', null)).toBe(false);
    expect(calls).toEqual(['goBack', 'goForward']);
  });
});

describe('reload and stop', () => {
  test('Ctrl+Shift+R, Cmd+Shift+R and Shift+F5 hard-reload and never call plain reload', () => {
    expect(press({ control: true, shift: true, key: 'R' })).toBe(true);
    expect(press({ meta: true, shift: true, key: 'r' })).toBe(true);
    expect(press({ shift: true, key: 'F5' })).toBe(true);
    expect(calls).toEqual([
      'reloadTab({"ignoreCache":true})',
      'reloadTab({"ignoreCache":true})',
      'reloadTab({"ignoreCache":true})',
    ]);
  });

  test('Ctrl+R, Cmd+R and F5 keep calling reload()', () => {
    expect(press({ control: true, key: 'r' })).toBe(true);
    expect(press({ meta: true, key: 'r' })).toBe(true);
    expect(press({ key: 'F5' })).toBe(true);
    expect(calls).toEqual(['reload', 'reload', 'reload']);
  });

  test('Alt+Shift+F5 does not reload', () => {
    expect(press({ alt: true, shift: true, key: 'F5' })).toBe(false);
    expect(calls).toEqual([]);
  });

  test('Esc from the shell stops a loading tab', () => {
    state.tabs = [{ id: 'a', loading: true }];
    expect(press({ key: 'Escape' }, 'shell')).toBe(true);
    expect(calls).toEqual(['stopLoading']);
  });

  test('Esc from a page view reaches the page even while loading', () => {
    state.tabs = [{ id: 'a', loading: true }];
    expect(press({ key: 'Escape' }, 'page')).toBe(false);
    expect(press({ key: 'Escape' })).toBe(false);
    expect(calls).toEqual([]);
  });

  test('Esc passes through to the page when nothing is loading and find is closed', () => {
    expect(press({ key: 'Escape' })).toBe(false);
    expect(calls).toEqual([]);
  });

  test('Esc closes the find bar before stopping a load', () => {
    findOpen = true;
    state.tabs = [{ id: 'a', loading: true }];
    expect(press({ key: 'Escape' })).toBe(true);
    expect(calls).toEqual(['closeFindBar']);
  });
});

describe('URL bar focus', () => {
  test.each([
    ['Ctrl+L', { control: true, key: 'l' }],
    ['F6', { key: 'F6' }],
    ['Alt+D', { alt: true, key: 'd' }],
  ] as const)('%s focuses the URL bar', (_label, input) => {
    expect(press(input)).toBe(true);
    expect(calls).toEqual(['focusShell']);
    expect(sent).toEqual(['shell:focus-url-bar']);
  });

  test('Ctrl+Shift+D still toggles dual mode, not the URL bar', () => {
    expect(press({ control: true, shift: true, key: 'D' })).toBe(true);
    expect(calls).toEqual(['toggleDualMode']);
    expect(sent).toEqual([]);
  });
});

describe('find next / previous', () => {
  test('F3 / Shift+F3 and Ctrl+G / Ctrl+Shift+G step matches while find is open', () => {
    findOpen = true;
    expect(press({ key: 'F3' })).toBe(true);
    expect(press({ shift: true, key: 'F3' })).toBe(true);
    expect(press({ control: true, key: 'g' })).toBe(true);
    expect(press({ control: true, shift: true, key: 'G' })).toBe(true);
    expect(calls).toEqual([
      'findNextMatch(true)',
      'findNextMatch(false)',
      'findNextMatch(true)',
      'findNextMatch(false)',
    ]);
  });

  test('F3 and Ctrl+G pass through when find is closed', () => {
    expect(press({ key: 'F3' })).toBe(false);
    expect(press({ control: true, key: 'g' })).toBe(false);
    expect(calls).toEqual([]);
  });
});

describe('window', () => {
  test('F11 toggles main window fullscreen', () => {
    expect(press({ key: 'F11' })).toBe(true);
    expect(press({ key: 'F11' })).toBe(true);
    expect(calls).toEqual(['setFullScreen(true)', 'setFullScreen(false)']);
  });

  test('Ctrl+U is not bound because the URL policy rejects view-source:', () => {
    expect(press({ control: true, key: 'u' })).toBe(false);
    expect(calls).toEqual([]);
  });
});
