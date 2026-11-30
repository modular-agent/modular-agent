import { describe, expect, it } from "vitest";

import {
  effectiveValue,
  originOf,
  overriddenBy,
  valueSeenFrom,
  withSource,
  type LayeredValue,
} from "./layered-settings";

describe("layered settings", () => {
  it("takes the value from the highest source that sets it", () => {
    const cases: [LayeredValue<string>, string, string][] = [
      [{ default: "d" }, "default", "d"],
      [{ default: "d", user: "u" }, "user", "u"],
      [{ default: "d", user: "u", workspace: "w" }, "workspace", "w"],
      [{ default: "d", user: "u", workspace: "w", command_line: "c" }, "command_line", "c"],
      [{ default: "d", command_line: "c" }, "command_line", "c"],
    ];
    for (const [value, origin, effective] of cases) {
      expect(originOf(value)).toBe(origin);
      expect(effectiveValue(value)).toBe(effective);
    }
  });

  it("treats a falsy value as set", () => {
    expect(originOf({ default: true, user: false })).toBe("user");
    expect(effectiveValue({ default: 1, workspace: 0 })).toBe(0);
    expect(effectiveValue({ default: "d", user: "" })).toBe("");
  });

  it("shows the edited source its own value or the one it inherits", () => {
    const value = { default: "d", user: "u", workspace: "w" };
    expect(valueSeenFrom(value, "user")).toBe("u");
    expect(valueSeenFrom(value, "workspace")).toBe("w");
    expect(valueSeenFrom({ default: "d", user: "u" }, "workspace")).toBe("u");
    expect(valueSeenFrom({ default: "d", workspace: "w" }, "user")).toBe("d");
    expect(valueSeenFrom({ default: "d", user: "u", command_line: "c" }, "user")).toBe("c");
  });

  it("names the source that hides the edited one", () => {
    const value = { default: "d", user: "u", workspace: "w" };
    expect(overriddenBy(value, "user")).toBe("workspace");
    expect(overriddenBy(value, "workspace")).toBeNull();
    expect(overriddenBy({ default: "d", workspace: "w" }, "user")).toBe("workspace");
    expect(overriddenBy({ ...value, command_line: "c" }, "workspace")).toBe("command_line");
  });

  it("sets and removes one source without touching the others", () => {
    const value = { default: "d", user: "u" };
    expect(withSource(value, "workspace", "w")).toEqual({
      default: "d",
      user: "u",
      workspace: "w",
    });
    expect(withSource(value, "user", null)).toEqual({ default: "d" });
    expect(value).toEqual({ default: "d", user: "u" });
  });
});
