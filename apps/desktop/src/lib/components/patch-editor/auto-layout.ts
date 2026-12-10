import type { Point, Rect } from "$lib/frames";

export type LayoutModule = Rect & {
  id: string;
  frame?: string;
  selected?: boolean;
  freeSize?: boolean;
};
export type LayoutFrame = Rect & { id: string; selected?: boolean };
export type LayoutEdge = { source: string; target: string };
export type LayoutResult = {
  positions: Map<string, Point>;
  frames: Map<string, Rect>;
};

type Item = Rect & { id: string; freeSize?: boolean; phase?: Point };
const order = (a: Item, b: Item) => a.y - b.y || a.id.localeCompare(b.id);
const overlaps = (a: Rect, b: Rect) =>
  a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height;

/** Strongly connected components: feedback edges are ordinary graph structure. */
function components(items: Item[], edges: LayoutEdge[]): string[][] {
  const adjacency = new Map(items.map((n) => [n.id, [] as string[]]));
  for (const e of edges) {
    if (adjacency.has(e.source) && adjacency.has(e.target)) adjacency.get(e.source)!.push(e.target);
  }
  let index = 0;
  const indices = new Map<string, number>();
  const low = new Map<string, number>();
  const stack: string[] = [];
  const active = new Set<string>();
  const result: string[][] = [];
  function visit(id: string) {
    indices.set(id, index);
    low.set(id, index++);
    stack.push(id);
    active.add(id);
    for (const next of adjacency.get(id)!) {
      if (!indices.has(next)) {
        visit(next);
        low.set(id, Math.min(low.get(id)!, low.get(next)!));
      } else if (active.has(next)) {
        low.set(id, Math.min(low.get(id)!, indices.get(next)!));
      }
    }
    if (low.get(id) === indices.get(id)) {
      const group: string[] = [];
      let next: string;
      do {
        next = stack.pop()!;
        active.delete(next);
        group.push(next);
      } while (next !== id);
      result.push(group);
    }
  }
  for (const n of [...items].sort(order)) if (!indices.has(n.id)) visit(n.id);
  return result;
}

function snap(value: number, grid: number, phase = 0) {
  return Math.ceil((value - phase) / grid) * grid + phase;
}

/** Place a scope, retaining fixed objects and using pixel positions for free-size nodes. */
function arrange(
  items: Item[],
  edges: LayoutEdge[],
  movable: Set<string>,
  connected: Set<string>,
  grid: number,
  origin: Point,
  obstacles: Rect[] = [],
  constrainFollowers = true,
): Map<string, Point> {
  const positions = new Map(items.map((n) => [n.id, { x: n.x, y: n.y }]));
  const solids = items.filter((n) => connected.has(n.id));
  const followers = new Map<string, Item>();
  for (const n of items.filter((n) => !connected.has(n.id) && movable.has(n.id))) {
    const distance = (a: Item) =>
      (a.x + a.width / 2 - n.x - n.width / 2) ** 2 + (a.y + a.height / 2 - n.y - n.height / 2) ** 2;
    const nearest = [...solids].sort((a, b) => distance(a) - distance(b) || order(a, b))[0];
    if (nearest) followers.set(n.id, nearest);
  }
  const moving = items.filter((n) => movable.has(n.id) && connected.has(n.id));
  const occupied = [
    ...obstacles,
    ...items.filter((n) => !movable.has(n.id) || (!connected.has(n.id) && !followers.has(n.id))),
  ];
  function place(n: Item, desired: Point) {
    const quantize = (v: number, axis: "x" | "y") =>
      n.phase ? snap(v, grid, n.phase[axis]) : n.freeSize ? v : snap(v, grid);
    const rect = { ...n, x: quantize(desired.x, "x"), y: quantize(desired.y, "y") };
    // Each iteration passes at least one obstacle's bottom, so this terminates.
    for (;;) {
      const hits = occupied.filter((other) => overlaps(rect, other));
      if (!hits.length) break;
      rect.y = quantize(Math.max(...hits.map((r) => r.y + r.height)) + grid, "y");
    }
    occupied.push(rect);
    positions.set(n.id, { x: rect.x, y: rect.y });
  }

  const byId = new Map(moving.map((n) => [n.id, n]));
  const groups = components(moving, edges).map((ids) => ids.map((id) => byId.get(id)!).sort(order));
  const groupOf = new Map(groups.flatMap((g, i) => g.map((n) => [n.id, i] as const)));
  const outgoing = groups.map(() => new Set<number>());
  const incoming = groups.map(() => new Set<number>());
  for (const e of edges) {
    const a = groupOf.get(e.source),
      b = groupOf.get(e.target);
    if (a !== undefined && b !== undefined && a !== b) {
      outgoing[a].add(b);
      incoming[b].add(a);
    }
  }
  const seen = new Set<number>();
  let top = origin.y;
  // Pack weakly connected groups separately instead of interleaving their rows.
  for (const seed of groups.map((_, i) => i).sort((a, b) => order(groups[a][0], groups[b][0]))) {
    if (seen.has(seed)) continue;
    const weak: number[] = [];
    const pending = [seed];
    seen.add(seed);
    while (pending.length) {
      const i = pending.pop()!;
      weak.push(i);
      for (const next of [...outgoing[i], ...incoming[i]]) {
        if (!seen.has(next)) {
          seen.add(next);
          pending.push(next);
        }
      }
    }
    const degree = new Map(weak.map((i) => [i, incoming[i].size]));
    const rank = new Map(weak.map((i) => [i, 0]));
    const ready = weak.filter((i) => degree.get(i) === 0);
    while (ready.length) {
      const i = ready.shift()!;
      for (const next of outgoing[i]) {
        rank.set(next, Math.max(rank.get(next)!, rank.get(i)! + 1));
        degree.set(next, degree.get(next)! - 1);
        if (degree.get(next) === 0) ready.push(next);
      }
    }
    let left = origin.x;
    let bottom = top;
    for (let r = 0; r <= Math.max(...rank.values()); r++) {
      const column = weak
        .filter((i) => rank.get(i) === r)
        .sort((a, b) => order(groups[a][0], groups[b][0]))
        .flatMap((i) => groups[i]);
      let y = top;
      let right = left;
      for (const n of column) {
        place(n, { x: left, y });
        const p = positions.get(n.id)!;
        y = p.y + n.height + grid;
        right = Math.max(right, p.x + n.width + grid);
      }
      bottom = Math.max(bottom, y);
      left = right;
    }
    top = bottom;
  }
  for (const n of [...items].sort(order)) {
    const anchor = followers.get(n.id);
    if (!anchor) continue;
    const p = positions.get(anchor.id)!;
    place(n, {
      x: Math.max(constrainFollowers ? origin.x : -Infinity, p.x + n.x - anchor.x),
      y: Math.max(constrainFollowers ? origin.y : -Infinity, p.y + n.y - anchor.y),
    });
  }
  return positions;
}

/**
 * Pure layout in canvas coordinates. Membership and module dimensions never change.
 *
 * Only what is in scope is arranged, with one exception: when a frame has to
 * grow for the selected modules in it, everything to its right moves right and
 * everything below it moves down by the growth, selected or not, so that the
 * frame does not come to cover a module that is not in it.
 */
export function computeAutoLayout(
  modules: LayoutModule[],
  frames: LayoutFrame[],
  edges: LayoutEdge[],
  scope: "all" | "selection",
  gridSize: number,
): LayoutResult {
  const grid = Number.isFinite(gridSize) && gridSize > 0 ? gridSize : 240;
  const selectedFrames = new Set(
    frames.filter((f) => scope === "all" || f.selected).map((f) => f.id),
  );
  const movable = new Set(
    modules
      .filter((n) => scope === "all" || n.selected || (n.frame && selectedFrames.has(n.frame)))
      .map((n) => n.id),
  );
  const ids = new Set(modules.map((n) => n.id));
  const validEdges = edges.filter((e) => ids.has(e.source) && ids.has(e.target));
  const connected = new Set(validEdges.flatMap((e) => [e.source, e.target]));
  const positions = new Map(modules.map((n) => [n.id, { x: n.x, y: n.y }]));
  const rects = new Map(
    frames.map((f) => [f.id, { x: f.x, y: f.y, width: f.width, height: f.height }]),
  );
  const arrangedFrames = new Set<string>();
  const current = (n: LayoutModule) => ({ ...n, ...positions.get(n.id)! });
  // Read positions and rectangles as they are now: a frame arranged earlier
  // may have moved what a later one holds.
  for (const frame of [...frames].sort(order)) {
    const members = modules.filter((n) => n.frame === frame.id).map(current);
    if (!members.some((n) => movable.has(n.id))) continue;
    const full = selectedFrames.has(frame.id);
    const rect = rects.get(frame.id)!;
    const obstacles = full
      ? []
      : modules
          .filter(
            (n) =>
              n.frame !== frame.id &&
              (!movable.has(n.id) || (n.frame && arrangedFrames.has(n.frame))),
          )
          .map(current);
    const inner = arrange(
      members,
      validEdges,
      movable,
      connected,
      grid,
      { x: rect.x + grid, y: rect.y + grid },
      obstacles,
    );
    for (const [id, p] of inner) positions.set(id, p);
    if (full) {
      const bounds = members.map(current);
      const x = Math.min(rect.x, ...bounds.map((n) => n.x - grid));
      const y = Math.min(rect.y, ...bounds.map((n) => n.y - grid));
      rects.set(frame.id, {
        x,
        y,
        width: Math.max(0, ...bounds.map((n) => n.x + n.width + grid - x)),
        height: Math.max(0, ...bounds.map((n) => n.y + n.height + grid - y)),
      });
      continue;
    }
    arrangedFrames.add(frame.id);
    // A frame grows only for the members that moved, to the right and down.
    const moved = members
      .filter((n) => {
        const p = positions.get(n.id)!;
        return p.x !== n.x || p.y !== n.y;
      })
      .map(current);
    const width = Math.max(rect.width, ...moved.map((n) => n.x + n.width + grid - rect.x));
    const height = Math.max(rect.height, ...moved.map((n) => n.y + n.height + grid - rect.y));
    if (width === rect.width && height === rect.height) continue;
    rects.set(frame.id, { ...rect, width, height });
    // Make room for the growth instead of covering what is beside the frame,
    // which would put a module in no frame inside this one. Whole grid steps
    // keep the modules that are moved on the grid.
    const right = rect.x + rect.width;
    const bottom = rect.y + rect.height;
    const dx = snap(width - rect.width, grid);
    const dy = snap(height - rect.height, grid);
    for (const other of frames) {
      if (other.id === frame.id) continue;
      const r = rects.get(other.id)!;
      const by = { x: r.x >= right ? dx : 0, y: r.y >= bottom ? dy : 0 };
      if (!by.x && !by.y) continue;
      rects.set(other.id, { ...r, x: r.x + by.x, y: r.y + by.y });
      for (const n of modules.filter((n) => n.frame === other.id)) {
        const p = positions.get(n.id)!;
        positions.set(n.id, { x: p.x + by.x, y: p.y + by.y });
      }
    }
    // A module is in the frame its middle is on, so the middle decides here too.
    for (const n of modules.filter((n) => !n.frame || !rects.has(n.frame))) {
      const p = positions.get(n.id)!;
      const by = {
        x: p.x + n.width / 2 > right ? dx : 0,
        y: p.y + n.height / 2 > bottom ? dy : 0,
      };
      if (by.x || by.y) positions.set(n.id, { x: p.x + by.x, y: p.y + by.y });
    }
  }
  // Namespace frame ids separately: backend frame and module ids may be equal.
  const frameKey = (id: string) => `frame:${id}`;
  const moduleKey = (id: string) => `module:${id}`;
  const outer: Item[] = [
    ...modules
      .filter((n) => !n.frame || !rects.has(n.frame))
      .map((n) => ({ ...current(n), id: moduleKey(n.id) })),
    ...frames.map((f) => {
      const r = rects.get(f.id)!;
      return { ...r, id: frameKey(f.id), freeSize: true, phase: { x: r.x, y: r.y } };
    }),
  ];
  const owner = new Map(
    modules.map((n) => [n.id, n.frame && rects.has(n.frame) ? frameKey(n.frame) : moduleKey(n.id)]),
  );
  const outerEdges = validEdges.map((e) => ({
    source: owner.get(e.source)!,
    target: owner.get(e.target)!,
  }));
  const outerMovable = new Set([
    ...modules
      .filter((n) => movable.has(n.id) && (!n.frame || !rects.has(n.frame)))
      .map((n) => moduleKey(n.id)),
    ...[...selectedFrames].map(frameKey),
  ]);
  // Frames are layout units even when empty or containing only isolated modules.
  const outerConnected = new Set([...connected].map((id) => owner.get(id)!));
  for (const f of frames) outerConnected.add(frameKey(f.id));
  // Isolated modules can follow only other modules, never a frame rectangle.
  const outsideModules = outer.filter((n) => !n.id.startsWith("frame:"));
  const unattached = outsideModules.filter((n) => !outerConnected.has(n.id));
  const main = outer.filter((n) => outerConnected.has(n.id));
  const origin = outer.filter((n) => outerMovable.has(n.id));
  if (origin.length) {
    // Start where the connected ones are. A follower keeps its offset from its
    // anchor, so starting at a follower's corner would move the whole patch
    // towards it again on every run.
    const anchored = origin.filter((n) => outerConnected.has(n.id));
    const corner = anchored.length ? anchored : origin;
    const start = {
      x: Math.min(...corner.map((n) => n.x)),
      y: Math.min(...corner.map((n) => n.y)),
    };
    const hasAnchor = outsideModules.some((n) => outerConnected.has(n.id));
    const fixedIsolated = unattached.filter((n) => !outerMovable.has(n.id) || !hasAnchor);
    const placed = arrange(
      main,
      outerEdges,
      outerMovable,
      outerConnected,
      grid,
      start,
      fixedIsolated,
    );
    for (const n of modules.filter((n) => !n.frame || !rects.has(n.frame))) {
      const p = placed.get(moduleKey(n.id));
      if (p) positions.set(n.id, p);
    }
    for (const f of frames) {
      const old = rects.get(f.id)!;
      const p = placed.get(frameKey(f.id))!;
      // A frame moves by whole grid steps from where it was. Taking the step
      // count keeps rounding errors of a frame at a fractional position out of
      // its modules, and leaves the modules of a frame that stayed untouched.
      const dx = Math.round((p.x - old.x) / grid) * grid;
      const dy = Math.round((p.y - old.y) / grid) * grid;
      if (!dx && !dy) continue;
      rects.set(f.id, { ...old, x: old.x + dx, y: old.y + dy });
      for (const n of modules.filter((n) => n.frame === f.id)) {
        const q = positions.get(n.id)!;
        positions.set(n.id, { x: q.x + dx, y: q.y + dy });
      }
    }
    // Apply follower offsets from the original positions, with final solids as obstacles.
    // Explicitly seed anchors at their final locations without losing original offsets.
    const shifted = outsideModules.map((n) => {
      if (outerConnected.has(n.id)) return { ...n, ...placed.get(n.id)! };
      const anchors = outsideModules.filter((a) => outerConnected.has(a.id));
      const distance = (a: Item) =>
        (a.x + a.width / 2 - n.x - n.width / 2) ** 2 +
        (a.y + a.height / 2 - n.y - n.height / 2) ** 2;
      const anchor = anchors.sort((a, b) => distance(a) - distance(b) || order(a, b))[0];
      if (!anchor || !outerMovable.has(n.id)) return n;
      const p = placed.get(anchor.id)!;
      return { ...n, x: n.x + p.x - anchor.x, y: n.y + p.y - anchor.y };
    });
    const finalFollowers = arrange(
      shifted,
      [],
      new Set(unattached.filter((n) => outerMovable.has(n.id)).map((n) => n.id)),
      outerConnected,
      grid,
      start,
      [...rects.values()],
      false,
    );
    for (const n of unattached) {
      const id = n.id.slice("module:".length);
      positions.set(id, finalFollowers.get(n.id)!);
    }
  }
  return { positions, frames: rects };
}
