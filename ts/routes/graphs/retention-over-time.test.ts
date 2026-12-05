// Copyright: Ankitects Pty Ltd and contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

import { describe, expect, test } from "vitest";

import type { GraphsResponse } from "@generated/anki/stats_pb";
import { GraphRange } from "./graph-helpers";

import { gradientStops, rollingRetention, targetBand } from "./retention-over-time";

function day(reviews: number, passed: number) {
    return { reviews, passed };
}

describe("rollingRetention", () => {
    test("sums the day and the 13 days before it", () => {
        const days = new Map([
            [-14, day(10, 0)], // just outside today's window
            [-13, day(4, 2)],
            [0, day(6, 6)],
        ]);
        const points = rollingRetention(days, GraphRange.Month);
        expect(points).toHaveLength(31);
        const today = points[points.length - 1];
        expect(today.day).toBe(0);
        expect(today.reviews).toBe(10);
        expect(today.retention).toBeCloseTo(0.8);
        // two weeks ago, the window holds -27..-14
        expect(points.find((p) => p.day === -14)!.retention).toBe(0);
    });

    test("leaves gaps where the window has no reviews", () => {
        const points = rollingRetention(new Map([[-20, day(2, 1)]]), GraphRange.Month);
        expect(points.find((p) => p.day === -20)!.retention).toBe(0.5);
        expect(points.find((p) => p.day === -7)!.retention).toBe(0.5);
        expect(points.find((p) => p.day === -6)!.retention).toBeUndefined();
    });

    test("all time starts at the oldest day", () => {
        const points = rollingRetention(new Map([[-400, day(1, 1)]]), GraphRange.AllTime);
        expect(points[0].day).toBe(-400);
    });
});

describe("targetBand", () => {
    const data = (retentionOverTime: object) => ({ retentionOverTime }) as unknown as GraphsResponse;

    test("needs both ends", () => {
        expect(targetBand(data({ days: {} }))).toBeUndefined();
        expect(targetBand(data({ days: {}, targetMin: 0.6 }))).toBeUndefined();
    });

    test("carries the ideal band inside the target", () => {
        expect(
            targetBand(
                data({ days: {}, targetMin: 0.6, targetMax: 0.95, idealMin: 0.8, idealMax: 0.9 }),
            ),
        ).toEqual({ min: 0.6, max: 0.95, idealMin: 0.8, idealMax: 0.9 });
    });

    test("without an ideal band the whole target is the ideal one", () => {
        expect(targetBand(data({ days: {}, targetMin: 0.6, targetMax: 0.95 }))).toEqual({
            min: 0.6,
            max: 0.95,
            idealMin: 0.6,
            idealMax: 0.95,
        });
    });
});

describe("gradientStops", () => {
    test("puts a stop in the middle of each band", () => {
        // graph from 75% to 100%: 0.05 of retention is a fifth of the height
        const stops = gradientStops({ min: 0.8, max: 0.95, idealMin: 0.85, idealMax: 0.9 }, 0.75);
        const expected = [0, 0.1, 0.3, 0.5, 0.7, 0.9, 1];
        expect(stops).toHaveLength(expected.length);
        stops.forEach((stop, i) => expect(stop).toBeCloseTo(expected[i]));
    });

    test("stays in order when bands are empty", () => {
        // a target up to 100%, and the ideal band the whole target
        const stops = gradientStops({ min: 0.8, max: 1, idealMin: 0.8, idealMax: 1 }, 0.75);
        expect([...stops].sort((a, b) => a - b)).toEqual(stops);
        expect(stops[1]).toBe(0);
    });
});
