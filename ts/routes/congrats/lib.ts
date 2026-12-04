// Copyright: Ankitects Pty Ltd and contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

import type { CongratsInfoResponse } from "@generated/anki/scheduler_pb";
import * as tr from "@generated/ftl";
import { naturalUnit, unitAmount, unitName } from "@tslib/time";

export function buildNextLearnMsg(info: CongratsInfoResponse): string {
    const secsUntil = info.secsUntilNextLearn;
    // next learning card not due today?
    if (secsUntil >= 86_400) {
        return "";
    }

    const unit = naturalUnit(secsUntil);
    const amount = Math.round(unitAmount(unit, secsUntil));
    const unitStr = unitName(unit);
    const nextLearnDue = tr.schedulingNextLearnDue({
        amount,
        unit: unitStr,
    });
    const remaining = tr.schedulingLearnRemaining({
        remaining: info.learnRemaining,
    });
    return `${nextLearnDue} ${remaining}`;
}

/** A recall (0-1) as a whole percent, rounded down, so that "below" it stays
true of every card that was studied. */
export function wholePercentBelow(recall: number): number {
    // the small margin keeps eg 0.29 from becoming 28
    return Math.floor(recall * 100 + 1e-6);
}

export type RecallVsTarget = "below" | "inside" | "above";

/** Where a recall (0-1) falls against the minimum and maximum desired
retention: inside covers [min, max). */
export function recallVsTarget(recall: number, min: number, max: number): RecallVsTarget {
    if (recall < min) {
        return "below";
    }
    return recall < max ? "inside" : "above";
}

/** The sentence saying below which predicted recall every card was
reviewed, and how that compares to the deck's target when it is known. */
export function buildReviewedBelowMsg(
    recall: number,
    target?: { min: number; max: number },
): string {
    const percent = String(wholePercentBelow(recall));
    if (!target) {
        return tr.schedulingTimeBudgetReviewedBelow({ percent });
    }
    const min = String(Math.round(target.min * 100));
    const max = String(Math.round(target.max * 100));
    switch (recallVsTarget(recall, target.min, target.max)) {
        case "below":
            return tr.schedulingTimeBudgetReviewedBelowUnderTarget({ percent, min, max });
        case "inside":
            return tr.schedulingTimeBudgetReviewedBelowInTarget({ percent, min, max });
        case "above":
            return tr.schedulingTimeBudgetReviewedBelowOverTarget({ percent, max });
    }
}
