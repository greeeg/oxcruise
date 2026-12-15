import { describe, expect, it } from "vitest";
import { formatNumber } from "./format";

describe("formatNumber", () => {
  it("formats integers in en-GB", () => {
    expect(formatNumber(0)).toBe("0");
    expect(formatNumber(42)).toBe("42");
    expect(formatNumber(999)).toBe("999");
    expect(formatNumber(1000)).toBe("1,000");
    expect(formatNumber(41207)).toBe("41,207");
    expect(formatNumber(1234567)).toBe("1,234,567");
  });

  it("formats negative numbers and decimals in en-GB", () => {
    expect(formatNumber(-41207)).toBe("-41,207");
    expect(formatNumber(1234.5)).toBe("1,234.5");
  });
});
