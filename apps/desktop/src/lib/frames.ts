import type { FrameSpec } from "tauri-plugin-modular-agent-api";

import type { CanvasNode, FrameNode, PatchNode } from "./types";

export type Point = { x: number; y: number };
export type Rect = Point & { width: number; height: number };

export const FRAME_DEFAULT_WIDTH = 480;
export const FRAME_DEFAULT_HEIGHT = 320;

/** Class of the part of a frame it is dragged and selected by. */
export const FRAME_DRAG_HANDLE = "frame-header";

// Below every module node, `background` ones (-1001) included, also while the
// frame is selected: xyflow's elevateNodesOnSelect adds 1000.
const FRAME_Z_INDEX = -3000;

const FRAME_NODE_PREFIX = "frame:";

/**
 * Id of the node that stands for a frame. A frame's id is only unique among
 * the frames of its patch, so it could equal a module's.
 */
export function frameNodeId(frameId: string): string {
  return FRAME_NODE_PREFIX + frameId;
}

export function isFrameNode(node: CanvasNode): node is FrameNode {
  return node.type === "frame";
}

export function frameSpecToNode(frame: FrameSpec): FrameNode {
  return {
    id: frameNodeId(frame.id),
    type: "frame",
    data: { ...frame },
    position: { x: frame.x ?? 0, y: frame.y ?? 0 },
    width: frame.width || FRAME_DEFAULT_WIDTH,
    height: frame.height || FRAME_DEFAULT_HEIGHT,
    zIndex: FRAME_Z_INDEX,
    dragHandle: `.${FRAME_DRAG_HANDLE}`,
  };
}

/** The frame as its spec, with where its node is now. */
export function frameNodeToSpec(node: FrameNode): FrameSpec {
  return { ...node.data, ...frameRect(node) };
}

export function frameRect(node: FrameNode): Rect {
  return {
    x: node.position.x,
    y: node.position.y,
    width: node.width ?? node.measured?.width ?? FRAME_DEFAULT_WIDTH,
    height: node.height ?? node.measured?.height ?? FRAME_DEFAULT_HEIGHT,
  };
}

function findFrameNode(nodes: CanvasNode[], frameId: string): FrameNode | undefined {
  const id = frameNodeId(frameId);
  return nodes.find((node): node is FrameNode => node.id === id && isFrameNode(node));
}

/**
 * Where a node is on the canvas, which is what a spec stores. The position
 * of a module in a frame is relative to the frame's.
 */
export function canvasPosition(node: CanvasNode, nodes: CanvasNode[]): Point {
  const parent = node.parentId ? nodes.find((n) => n.id === node.parentId) : undefined;
  if (!parent) return { x: node.position.x, y: node.position.y };
  return { x: parent.position.x + node.position.x, y: parent.position.y + node.position.y };
}

/** The parent and the position a module in `frameId` has at a canvas position. */
export function positionInFrame(
  position: Point,
  frameId: string | null | undefined,
  nodes: CanvasNode[],
): { position: Point; parentId?: string } {
  const frame = frameId ? findFrameNode(nodes, frameId) : undefined;
  if (!frame) return { position: { x: position.x, y: position.y } };
  return {
    position: { x: position.x - frame.position.x, y: position.y - frame.position.y },
    parentId: frame.id,
  };
}

/** A module node at a canvas position, in a frame or in none. */
export function placeNode(
  node: PatchNode,
  position: Point,
  frameId: string | null,
  nodes: CanvasNode[],
): PatchNode {
  const { frame: _frame, ...data } = node.data;
  const { parentId: _parentId, ...rest } = node;
  return {
    ...rest,
    ...positionInFrame(position, frameId, nodes),
    // Absent rather than null, as the backend's spec has it.
    data: frameId ? { ...data, frame: frameId } : data,
  } as PatchNode;
}

export function rectContains(rect: Rect, point: Point): boolean {
  return (
    point.x >= rect.x &&
    point.x <= rect.x + rect.width &&
    point.y >= rect.y &&
    point.y <= rect.y + rect.height
  );
}

/**
 * Id of the frame whose rectangle holds a canvas point: the one listed last,
 * which is drawn on top, when several do.
 */
export function frameAt(nodes: CanvasNode[], point: Point): string | null {
  let found: string | null = null;
  for (const node of nodes) {
    if (isFrameNode(node) && rectContains(frameRect(node), point)) found = node.data.id;
  }
  return found;
}

/**
 * `nodes` with the frames ahead of the modules, each group in its order.
 * xyflow resolves a child against the nodes listed before it. Returns `nodes`
 * itself when it is already so.
 */
export function framesFirst(nodes: CanvasNode[]): CanvasNode[] {
  let seenModule = false;
  let ordered = true;
  for (const node of nodes) {
    if (!isFrameNode(node)) seenModule = true;
    else if (seenModule) ordered = false;
  }
  if (ordered) return nodes;
  return [...nodes.filter(isFrameNode), ...nodes.filter((node) => !isFrameNode(node))];
}

/**
 * `nodes` without a frame. The modules that were in it stay where they are
 * on the canvas, in no frame.
 */
export function withoutFrame(nodes: CanvasNode[], frameId: string): CanvasNode[] {
  const id = frameNodeId(frameId);
  return nodes
    .filter((node) => node.id !== id)
    .map((node) =>
      node.parentId === id && !isFrameNode(node)
        ? placeNode(node, canvasPosition(node, nodes), null, nodes)
        : node,
    );
}

/**
 * `nodes` with a frame at a new rectangle. The modules in it stay where they
 * are on the canvas: resizing a frame does not move what it holds.
 */
export function withFrameRect(nodes: CanvasNode[], frameId: string, rect: Rect): CanvasNode[] {
  const frame = findFrameNode(nodes, frameId);
  if (!frame) return nodes;
  const dx = rect.x - frame.position.x;
  const dy = rect.y - frame.position.y;
  return nodes.map((node) => {
    if (node === frame) {
      return {
        ...frame,
        position: { x: rect.x, y: rect.y },
        width: rect.width,
        height: rect.height,
      };
    }
    if (node.parentId !== frame.id || (dx === 0 && dy === 0)) return node;
    return { ...node, position: { x: node.position.x - dx, y: node.position.y - dy } };
  });
}
