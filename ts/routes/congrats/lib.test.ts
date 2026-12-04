// Copyright: Ankitects Pty Ltd and contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

import { describe, expect, test } from "vitest";

import { wholePercentBelow } from "./lib";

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
