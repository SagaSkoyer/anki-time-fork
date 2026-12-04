// Copyright: Ankitects Pty Ltd and contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

import { describe, expect, test } from "vitest";

import { recallVsTarget, wholePercentBelow } from "./lib";

describe("wholePercentBelow", () => {
    test("rounds down", () => {
        expect(wholePercentBelow(0.857)).toBe(85);
        expect(wholePercentBelow(0.999)).toBe(99);
    });

    test("keeps exact percents despite float error", () => {
        expect(wholePercentBelow(0.29)).toBe(29);
        expect(wholePercentBelow(0.57)).toBe(57);
        expect(wholePercentBelow(1)).toBe(100);
    });
});

describe("recallVsTarget", () => {
    test("compares with the minimum and maximum", () => {
        expect(recallVsTarget(0.55, 0.6, 0.95)).toBe("below");
        expect(recallVsTarget(0.6, 0.6, 0.95)).toBe("inside");
        expect(recallVsTarget(0.83, 0.6, 0.95)).toBe("inside");
        expect(recallVsTarget(0.95, 0.6, 0.95)).toBe("above");
        expect(recallVsTarget(0.96, 0.6, 0.95)).toBe("above");
    });
});
