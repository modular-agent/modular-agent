import { describe, expect, it } from "vitest";

import { compatiblePorts, portMode, portModeLabel } from "./port-modes";

describe("port delivery modes", () => {
  it("keeps old definitions and config ports as Value ports", () => {
    expect(portMode(undefined, "input", "value")).toBe("value");
    expect(portMode({ kind: "Module", name: "test" }, "input", "config:x")).toBe("value");
  });
  it("rejects direct Value/Stream wires but accepts dual-mode processors", () => {
    expect(compatiblePorts("value", "stream")).toBe(false);
    expect(compatiblePorts("stream", "value")).toBe(false);
    for (const mode of ["value", "stream", "both"] as const) {
      expect(compatiblePorts("both", mode)).toBe(true);
      expect(compatiblePorts(mode, "both")).toBe(true);
      expect(compatiblePorts(mode, mode)).toBe(true);
    }
  });
  it("resolves source and target metadata independently", () => {
    const def = {
      kind: "Module",
      name: "Run",
      port_modes: { outputs: { body: "stream" as const } },
    };
    expect(portMode(def, "output", "body")).toBe("stream");
    expect(portMode(def, "input", "body")).toBe("value");
    expect(portModeLabel("stream")).toContain("explicit end");
  });
});
