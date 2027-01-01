import { toast } from "svelte-sonner";
import { addConnection, removeConnection, updateModuleSpec } from "tauri-plugin-modular-agent-api";
import { afterEach, expect, it, vi } from "vitest";

import { patchToFlow } from "$lib/module";

import { EditorState, type EditorStateProps } from "./context.svelte";
import { removeHistory } from "./history.svelte";

vi.mock("$app/navigation", () => ({ goto: vi.fn() }));
vi.mock("svelte-sonner", () => ({ toast: { error: vi.fn() } }));
vi.mock("tauri-plugin-modular-agent-api", () => ({
  addConnection: vi.fn(),
  removeConnection: vi.fn(),
  updateModuleSpec: vi.fn(),
}));
vi.mock("$lib/module", async (importOriginal) => ({
  ...(await importOriginal<typeof import("$lib/module")>()),
  getModuleDefinitions: () => ({}),
}));

function createEditor() {
  const flow = patchToFlow(
    { id: "p", name: "Test", running: false },
    {
      modules: ["a", "b"].map((id) => ({
        id,
        def_name: "test",
        inputs: ["in"],
        outputs: ["out"],
        configs: {},
        x: 0,
        y: 0,
      })),
      connections: [],
      viewport: null,
    },
  );
  const svelteFlow = { updateNodeData: vi.fn(), updateNode: vi.fn() };
  const editor = new EditorState({
    patch_id: () => flow.id,
    flow: () => flow,
    svelteFlow: svelteFlow as unknown as EditorStateProps["svelteFlow"],
  });
  editor.nodes = flow.nodes;
  return editor;
}

afterEach(() => {
  removeHistory("p");
  vi.restoreAllMocks();
  vi.clearAllMocks();
});

const connection = { source: "a", sourceHandle: "out", target: "b", targetHandle: "in" };

it("records a successful void connection call and supports undo and redo", async () => {
  const editor = createEditor();
  const edge = { id: "e", ...connection };
  editor.edges = [edge];
  vi.mocked(addConnection).mockResolvedValueOnce(undefined);
  await editor.handleOnConnect(connection);
  expect(editor.edges).toEqual([edge]);
  expect(addConnection).toHaveBeenCalledTimes(1);
  expect(editor.history.dirty).toBe(true);
  await editor.undo();
  expect(removeConnection).toHaveBeenCalledTimes(1);
  expect(editor.edges).toEqual([]);
  expect(editor.history.dirty).toBe(false);
  await editor.redo();
  expect(addConnection).toHaveBeenCalledTimes(2);
  expect(editor.edges).toMatchObject([connection]);
});

it("rolls back only the provisional edge on failure", async () => {
  const editor = createEditor();
  const existing = { id: "old", ...connection, targetHandle: "other" };
  editor.edges = [existing, { id: "new", ...connection }];
  vi.spyOn(console, "error").mockImplementation(() => {});
  vi.mocked(addConnection).mockRejectedValueOnce(new Error("rejected"));
  await editor.handleOnConnect(connection);
  expect(editor.edges).toEqual([existing]);
  expect(editor.history.canUndo).toBe(false);
  expect(toast.error).toHaveBeenCalledOnce();
});

it("recognizes an existing edge when default handles are omitted", () => {
  const editor = createEditor();
  const edge = { id: "old", source: "a", target: "b" };
  editor.edges = [edge];
  expect(editor.findConnection({ ...edge, sourceHandle: null, targetHandle: null })).toBe(edge);
  expect(editor.findConnection(connection)).toBeUndefined();
});

it("keeps the original title and history when a title edit fails", async () => {
  const editor = createEditor();
  vi.spyOn(console, "error").mockImplementation(() => {});
  vi.mocked(updateModuleSpec).mockRejectedValueOnce(new Error("rejected"));
  await editor.updateNodeExtension("a", "title", null, "Custom");
  expect(editor.props.svelteFlow.updateNodeData).not.toHaveBeenCalled();
  expect(editor.history.canUndo).toBe(false);
  expect(toast.error).toHaveBeenCalledOnce();
});

it("persists titles and title resets across history reuse", async () => {
  const editor = createEditor();
  await editor.updateNodeExtension("a", "title", null, "Custom");
  expect(updateModuleSpec).toHaveBeenLastCalledWith("a", { title: "Custom" });
  editor.history.markSaved();
  const reopened = createEditor();
  expect(reopened.history).toBe(editor.history);
  expect(reopened.history.canUndo).toBe(true);
  await reopened.updateNodeExtension("a", "title", "Custom", null);
  expect(updateModuleSpec).toHaveBeenLastCalledWith("a", { title: null });
  expect(reopened.props.svelteFlow.updateNodeData).toHaveBeenLastCalledWith("a", {
    title: undefined,
  });
  expect(reopened.history.dirty).toBe(true);
  await reopened.undo();
  expect(updateModuleSpec).toHaveBeenLastCalledWith("a", { title: "Custom" });
  expect(reopened.history.dirty).toBe(false);
  expect(reopened.history.canRedo).toBe(true);
  await reopened.redo();
  expect(updateModuleSpec).toHaveBeenLastCalledWith("a", { title: null });
  expect(reopened.history.canRedo).toBe(false);
});

it("persists all dragged nodes and undoes the selection as one move", async () => {
  const editor = createEditor();
  editor.handleNodeDragStart(editor.nodes);
  for (const node of editor.nodes) node.position = { x: 15, y: 20 };
  await editor.handleNodeDragStop(editor.nodes);
  expect(vi.mocked(updateModuleSpec).mock.calls).toEqual([
    ["a", { x: 15, y: 20 }],
    ["b", { x: 15, y: 20 }],
  ]);
  await editor.undo();
  expect(vi.mocked(updateModuleSpec).mock.calls.slice(2)).toEqual([
    ["a", { x: 0, y: 0 }],
    ["b", { x: 0, y: 0 }],
  ]);
  expect(editor.history.canUndo).toBe(false);
});

it("skips unchanged nodes and restores a move rejected by the backend", async () => {
  const editor = createEditor();
  editor.handleNodeDragStart(editor.nodes);
  editor.nodes[0].position = { x: 20, y: 0 };
  vi.mocked(updateModuleSpec).mockRejectedValueOnce(new Error("rejected"));
  await editor.handleNodeDragStop(editor.nodes);
  expect(updateModuleSpec).toHaveBeenCalledOnce();
  expect(editor.props.svelteFlow.updateNode).toHaveBeenCalledWith("a", {
    position: { x: 0, y: 0 },
  });
  expect(editor.history.canUndo).toBe(false);
});
