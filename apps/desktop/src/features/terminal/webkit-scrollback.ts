// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/* oxlint-disable eslint/no-underscore-dangle -- xterm.js names its internal properties this way. */

type Line = {
  length: number;
  isWrapped: boolean;
  _data: Uint32Array;
  _combined: Record<number, unknown>;
  _extendedAttrs: Record<number, unknown>;
  getFg(column: number): number;
  getBg(column: number): number;
  clone: (this: Line) => Line;
  copyFrom: (this: Line, source: Line) => void;
};

type Ring = {
  isFull: boolean;
  length: number;
  maxLength: number;
  get(index: number): Line | undefined;
  set(index: number, line: Line): void;
  recycle(): Line;
};

type Buffer = {
  lines: Ring;
  ybase: number;
  ydisp: number;
  scrollTop: number;
  scrollBottom: number;
};

type Attributes = { fg: number; bg: number };

type BufferService = {
  cols: number;
  buffer: Buffer;
  isUserScrolling: boolean;
  _cachedBlankLine?: Line;
  scroll(attributes: Attributes, wrapped?: boolean): void;
  buffers: {
    normal: Buffer;
    reset(): void;
    resize(cols: number, rows: number): void;
  };
};

type Viewport = {
  _sync(position?: number): void;
  _renderService: { addRefreshCallback(callback: () => void): number };
};

type DomRowFactory = {
  _selectionStart?: [number, number];
  _selectionEnd?: [number, number];
  _themeService: {
    colors: object;
    onChangeColors(listener: () => void): { dispose(): void };
  };
  _characterJoinerService: { _characterJoiners: unknown[] };
  _decorationService: { _decorations: { _array: unknown[]; _insertedValues: unknown[] } };
  createRow: (
    line: Line,
    row: number,
    cursor: boolean,
    style: string | undefined,
    inactiveStyle: string | undefined,
    cursorX: number,
    blink: boolean,
    width: number,
    widthCache: unknown,
    linkStart: number,
    linkEnd: number,
  ) => HTMLSpanElement[];
};

type DomRenderer = {
  _rowFactory: DomRowFactory;
  _rowElements: HTMLDivElement[];
  clear(): void;
  dispose(): void;
  handleCharSizeChanged(): void;
  handleResize(cols: number, rows: number): void;
};

type BrowserCore = {
  _bufferService: BufferService;
  _viewport?: Viewport;
  _selectionService?: { _model: { selectionStart?: [number, number] } };
  _scrollEventFilter?: (position: number) => boolean;
  _renderService?: { _renderer: { value?: DomRenderer } };
  options: { screenReaderMode?: boolean };
};

const RECENT_ROWS = 64;

function empty(metadata: Record<number, unknown>): boolean {
  for (const key in metadata) {
    if (Object.hasOwn(metadata, key)) return false;
  }
  return true;
}

function sameCells(a: Line, b: Line): boolean {
  if (a.isWrapped !== b.isWrapped || a._data.length !== b._data.length) return false;
  for (let i = 0; i < a._data.length; i += 1) {
    if (a._data[i] !== b._data[i]) return false;
  }
  return true;
}

/** Private xterm.js 6.0.0 integration, applied per terminal. */
export function optimizeWebKitScrollback(terminal: object): void {
  const core: unknown = Reflect.get(terminal, "_core");
  if (!isBrowserCore(core)) return;
  const service = core._bufferService;
  const initial = service.buffer.lines.get(0);
  if (!initial || !(initial._data instanceof Uint32Array)) return;

  reuseHistory(service, initial);
  deferViewportSync(core);
  reuseRenderedRows(core);
}

function isBrowserCore(value: unknown): value is BrowserCore {
  if (typeof value !== "object" || value === null) return false;
  const service: unknown = Reflect.get(value, "_bufferService");
  if (typeof service !== "object" || !service) return false;
  const buffer: unknown = Reflect.get(service, "buffer");
  if (typeof buffer !== "object" || !buffer) return false;
  const lines: unknown = Reflect.get(buffer, "lines");
  return (
    typeof lines === "object" &&
    lines !== null &&
    typeof Reflect.get(lines, "get") === "function" &&
    typeof Reflect.get(lines, "recycle") === "function" &&
    typeof Reflect.get(service, "scroll") === "function"
  );
}

function reuseHistory(service: BufferService, initial: Line): void {
  const buffers = service.buffers;
  const stockScroll = service.scroll.bind(service);
  const stockResize = buffers.resize.bind(buffers);
  const stockReset = buffers.reset.bind(buffers);
  const stockCopy = initial.copyFrom;
  const immutable = new WeakSet<Line>();
  const recent = new Map<number, Line>();
  let activeRing: Ring | undefined;
  let reusable: Line | undefined;
  let plainRow: Line | undefined;
  let blankTemplate: Line | undefined;
  let blankIsPlain = false;

  // A completed row can be shared only when all cell data matches and no
  // combined glyph or extended attribute needs an independent owner.
  function archive(line: Line): Line {
    const cells = line._data;
    if (cells.length < 3 || !empty(line._combined) || !empty(line._extendedAttrs)) return line;
    const key = cells[0]! ^ cells[1]! ^ cells[2]! ^ cells[cells.length - 3]!;
    const candidate = recent.get(key);
    if (candidate && sameCells(line, candidate)) return candidate;
    if (recent.size === RECENT_ROWS && !recent.has(key)) {
      const oldest = recent.keys().next();
      if (!oldest.done) recent.delete(oldest.value);
    }
    recent.set(key, line);
    immutable.add(line);
    return line;
  }

  function copyBlank(this: Line, source: Line): void {
    if (blankTemplate !== source) {
      // BufferService reuses the same blank template until its width or
      // erase attributes change. Only its wrap flag changes in between.
      blankTemplate = source;
      blankIsPlain = empty(source._combined) && empty(source._extendedAttrs);
    }
    if (
      this.length === source.length &&
      blankIsPlain &&
      (this === plainRow || (empty(this._combined) && empty(this._extendedAttrs)))
    ) {
      this._data.set(source._data);
      this.isWrapped = source.isWrapped;
      return;
    }
    stockCopy.call(this, source);
  }

  function followRing(lines: Ring): void {
    if (activeRing === lines) return;
    activeRing = lines;
    recent.clear();
    const recycle = lines.recycle.bind(lines);
    lines.recycle = () => {
      const retired = recycle();
      // Let xterm advance the ring and deliver its trim event first. Then give
      // the parser an exclusively owned bottom row to clear.
      const next = reusable ?? (immutable.has(retired) ? retired.clone() : retired);
      reusable = undefined;
      if (next !== retired) lines.set(lines.length - 1, next);
      if (next.copyFrom !== copyBlank) next.copyFrom = copyBlank;
      return next;
    };
  }

  buffers.resize = (cols, rows) => {
    const normal = buffers.normal;
    if (normal.lines === activeRing) {
      // Reflow can edit old lines, so hand each history entry its own data.
      for (let i = 0; i < normal.ybase; i += 1) {
        const line = normal.lines.get(i);
        if (line && immutable.has(line)) normal.lines.set(i, line.clone());
      }
      recent.clear();
    }
    stockResize(cols, rows);
  };
  buffers.reset = () => {
    activeRing = undefined;
    recent.clear();
    stockReset();
  };

  service.scroll = (attributes, wrapped) => {
    const buffer = service.buffer;
    const { lines, scrollTop, scrollBottom, ybase } = buffer;
    if (
      buffer !== buffers.normal ||
      scrollTop !== 0 ||
      ybase + scrollBottom !== lines.length - 1 ||
      lines.maxLength <= lines.length - ybase ||
      (lines.isFull && ybase === 0)
    ) {
      stockScroll(attributes, wrapped);
      return;
    }
    const leaving = lines.get(ybase);
    if (!leaving) {
      stockScroll(attributes, wrapped);
      return;
    }

    followRing(lines);
    const stored = archive(leaving);
    const previous = reusable;
    const previousPlainRow = plainRow;
    reusable = stored === leaving ? undefined : leaving;
    plainRow = reusable;
    if (reusable) lines.set(ybase, stored);
    const template = service._cachedBlankLine;
    const stockClone =
      reusable &&
      !lines.isFull &&
      template?.length === service.cols &&
      template.getFg(0) === attributes.fg &&
      template.getBg(0) === attributes.bg
        ? template.clone
        : undefined;
    if (template && stockClone) {
      template.clone = function () {
        if (!reusable) return stockClone.call(this);
        const next = reusable;
        reusable = undefined;
        copyBlank.call(next, this);
        return next;
      };
    }
    try {
      stockScroll(attributes, wrapped);
    } finally {
      if (template && stockClone) template.clone = stockClone;
      reusable = previous;
      plainRow = previousPlainRow;
    }
  };
}

function deferViewportSync(core: BrowserCore): void {
  const service = core._bufferService;
  let previousBuffer: Buffer | undefined;
  let previousPosition: number | undefined;
  // The pinned xterm patch calls this before allocating the event.
  core._scrollEventFilter = (position) => {
    const buffer = service.buffer;
    if (
      previousBuffer === buffer &&
      previousPosition === position &&
      buffer.lines.isFull &&
      !service.isUserScrolling &&
      !core.options.screenReaderMode &&
      !core._selectionService?._model.selectionStart
    )
      return false;
    previousBuffer = buffer;
    previousPosition = position;
    return true;
  };

  const viewport = core._viewport;
  if (
    typeof viewport?._sync !== "function" ||
    typeof viewport._renderService?.addRefreshCallback !== "function"
  )
    return;
  const sync = viewport._sync.bind(viewport);
  let queued = false;
  viewport._sync = (position) => {
    if (position !== undefined || service.isUserScrolling || core.options.screenReaderMode) {
      sync(position);
      return;
    }
    if (queued) return;
    queued = true;
    viewport._renderService.addRefreshCallback(() => {
      queued = false;
      sync();
    });
  };
}

function reuseRenderedRows(core: BrowserCore): void {
  const renderer = core._renderService?._renderer.value;
  if (
    !renderer ||
    typeof renderer._rowFactory?.createRow !== "function" ||
    !Array.isArray(renderer._rowElements)
  )
    return;

  const factory = renderer._rowFactory;
  const decorations = factory._decorationService._decorations;
  const createRow = factory.createRow.bind(factory);
  const resize = renderer.handleResize.bind(renderer);
  const clear = renderer.clear.bind(renderer);
  const charSizeChanged = renderer.handleCharSizeChanged.bind(renderer);
  const dispose = renderer.dispose.bind(renderer);
  const inspected = new WeakSet<HTMLDivElement>();
  const rows = new Map<
    number,
    { cells: Uint32Array; colors: object; width: number; nodes: HTMLSpanElement[] }
  >();

  function guardReplacement(elements: readonly HTMLDivElement[]): void {
    for (const row of elements) {
      if (inspected.has(row)) continue;
      inspected.add(row);
      const replace = row.replaceChildren.bind(row);
      row.replaceChildren = (...nodes) => {
        let child = row.firstChild;
        let offset = 0;
        while (child && child === nodes[offset]) {
          child = child.nextSibling;
          offset += 1;
        }
        if (child === null && offset === nodes.length) return;
        replace(...nodes);
      };
    }
  }

  guardReplacement(renderer._rowElements);
  const colorsChanged = factory._themeService.onChangeColors(() => rows.clear());
  renderer.dispose = () => {
    colorsChanged.dispose();
    rows.clear();
    dispose();
  };
  renderer.clear = () => {
    rows.clear();
    clear();
  };
  renderer.handleResize = (cols, visibleRows) => {
    rows.clear();
    resize(cols, visibleRows);
    guardReplacement(renderer._rowElements);
  };
  renderer.handleCharSizeChanged = () => {
    rows.clear();
    charSizeChanged();
  };

  factory.createRow = (
    line,
    absoluteRow,
    cursor,
    style,
    inactive,
    cursorX,
    blink,
    width,
    widths,
    linkStart,
    linkEnd,
  ) => {
    const row = absoluteRow - core._bufferService.buffer.ydisp;
    const colors = factory._themeService.colors;
    const eligible =
      !cursor &&
      linkStart === -1 &&
      linkEnd === -1 &&
      !factory._selectionStart &&
      !factory._selectionEnd &&
      factory._characterJoinerService._characterJoiners.length === 0 &&
      decorations._array.length === 0 &&
      decorations._insertedValues.length === 0 &&
      empty(line._combined) &&
      empty(line._extendedAttrs);
    const previous = rows.get(row);
    const cells = line._data;
    if (
      eligible &&
      previous?.colors === colors &&
      previous.width === width &&
      previous.cells.length === cells.length
    ) {
      let offset = 0;
      while (offset < cells.length && previous.cells[offset] === cells[offset]) offset += 1;
      if (offset === cells.length) return previous.nodes;
    }
    const nodes = createRow(
      line,
      absoluteRow,
      cursor,
      style,
      inactive,
      cursorX,
      blink,
      width,
      widths,
      linkStart,
      linkEnd,
    );
    if (eligible) {
      const saved =
        previous?.cells.length === cells.length ? previous.cells : new Uint32Array(cells.length);
      saved.set(cells);
      rows.set(row, { cells: saved, colors, width, nodes });
    } else {
      rows.delete(row);
    }
    return nodes;
  };
}
