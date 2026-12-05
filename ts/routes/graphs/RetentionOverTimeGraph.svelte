<!--
Copyright: Ankitects Pty Ltd and contributors
License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html
-->
<script context="module" lang="ts">
    let instances = 0;
</script>

<script lang="ts">
    import type { GraphsResponse } from "@generated/anki/stats_pb";
    import * as tr from "@generated/ftl";

    import AxisTicks from "./AxisTicks.svelte";
    import Graph from "./Graph.svelte";
    import type { RevlogRange } from "./graph-helpers";
    import { defaultGraphBounds, GraphRange } from "./graph-helpers";
    import GraphRangeRadios from "./GraphRangeRadios.svelte";
    import HoverColumns from "./HoverColumns.svelte";
    import InputBox from "./InputBox.svelte";
    import NoDataOverlay from "./NoDataOverlay.svelte";
    import { renderRetentionOverTime, targetBand } from "./retention-over-time";

    export let sourceData: GraphsResponse | null = null;
    export let revlogRange: RevlogRange;
    let graphRange: GraphRange = GraphRange.ThreeMonths;

    const bounds = defaultGraphBounds();
    // the page can hold more than one of these graphs, so ids must differ
    const gradientId = `retention-band-gradient-${instances++}`;

    let svg: HTMLElement | SVGElement | null = null;

    $: if (sourceData) {
        renderRetentionOverTime(svg as SVGElement, bounds, sourceData, graphRange);
    }
    $: band = sourceData ? targetBand(sourceData) : undefined;

    const title = tr.statisticsRetentionOverTimeTitle();
    const subtitle = tr.statisticsRetentionOverTimeSubtitle();
</script>

<Graph {title} {subtitle}>
    <InputBox>
        <GraphRangeRadios bind:graphRange {revlogRange} followRevlog={true} />
    </InputBox>

    <svg bind:this={svg} viewBox={`0 0 ${bounds.width} ${bounds.height}`}>
        <defs>
            <linearGradient
                class="band-gradient"
                id={gradientId}
                x1="0"
                x2="0"
                y1="0"
                y2="1"
            >
                <stop class="above" offset="0" />
                <stop class="above" offset="0" />
                <stop class="target-edge" offset="0" />
                <stop class="ideal" offset="0" />
                <stop class="target-edge" offset="0" />
                <stop class="below" offset="0" />
                <stop class="below" offset="1" />
            </linearGradient>
        </defs>
        <rect class="band-gradient" fill="url(#{gradientId})" />
        <path class="retention-line" />
        <HoverColumns />
        <AxisTicks {bounds} />
        <NoDataOverlay {bounds} />
    </svg>

    {#if band}
        <div class="band-key">
            <div>
                <span class="swatch above"></span>
                {tr.statisticsRetentionOverTimeAboveTarget()}
            </div>
            <div>
                <span class="swatch target"></span>
                {tr.statisticsRetentionOverTimeTargetBand({
                    min: String(Math.round(band.min * 100)),
                    max: String(Math.round(band.max * 100)),
                })}
            </div>
            <div>
                <span class="swatch below"></span>
                {tr.statisticsRetentionOverTimeBelowTarget()}
            </div>
        </div>
    {/if}
</Graph>

<style lang="scss">
    $above: #eab308;
    $target: #22c55e;
    $below: #ef4444;

    .band-gradient {
        pointer-events: none;
    }
    // the band colours as they were, but blended: each is strongest in the
    // middle of its band
    stop {
        &.above {
            stop-color: $above;
            stop-opacity: 0.18;
        }
        &.target-edge {
            stop-color: $target;
            stop-opacity: 0.06;
        }
        &.ideal {
            stop-color: $target;
            stop-opacity: 0.18;
        }
        &.below {
            stop-color: $below;
            stop-opacity: 0.18;
        }
    }
    .band-key {
        display: flex;
        flex-direction: column;
        align-items: flex-start;
        width: fit-content;
        margin: 0 auto;
        gap: 0.2em;
        font-size: small;
    }
    .swatch {
        display: inline-block;
        width: 1em;
        height: 0.8em;
        margin-inline-end: 0.3em;
        vertical-align: middle;
        // small pieces of the gradient, as the graph blends them
        &.above {
            background: linear-gradient(rgba($above, 0.35), rgba($target, 0.15));
        }
        &.target {
            background: linear-gradient(
                rgba($target, 0.12),
                rgba($target, 0.35),
                rgba($target, 0.12)
            );
        }
        &.below {
            background: linear-gradient(rgba($target, 0.15), rgba($below, 0.35));
        }
    }
    .retention-line {
        fill: none;
        stroke: var(--state-review);
        stroke-width: 2;
        pointer-events: none;
    }
</style>
