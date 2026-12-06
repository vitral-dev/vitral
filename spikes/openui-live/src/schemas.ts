// What the model sees of each component: name, description and props (zod, `zod/v4`). No JSX here, so
// Node can load this file: src/prompt.ts builds the system prompt from it, and src/library.tsx adds
// the React renderers to the same definitions.
//
// Positional order is the order of the keys: required props first, optional last. `query` and `args`
// are plain strings and records on purpose: the catalog (src/catalog.ts) checks them when the screen
// renders and says what is wrong inline, instead of the parser silently dropping the component.
import { defineComponent } from "@openuidev/lang-core";
import { reactive } from "@openuidev/react-lang";
import { z } from "zod/v4";
import type { $ZodObject } from "zod/v4/core";

/** A definition without a renderer: `component` is filled in by src/library.tsx. */
function declare<T extends $ZodObject>(config: { name: string; description: string; props: T }) {
  return defineComponent({ ...config, component: null });
}

const aggregate = z.enum(["count", "sum"]);
const args = z.record(z.string(), z.any());

export const Text = declare({
  name: "Text",
  description: 'A line of text. Style "heading" for a section title, "muted" for a note; omit for normal text.',
  props: z.object({
    text: z.string(),
    style: z.enum(["heading", "muted"]).optional(),
  }),
});

export const Stat = declare({
  name: "Stat",
  description:
    'One number from a query, live: the count of its rows or the sum of one number column ("sum" needs the column).',
  props: z.object({
    label: z.string(),
    query: z.string(),
    args,
    aggregate,
    column: z.string().optional(),
  }),
});

export const LiveTable = declare({
  name: "LiveTable",
  description: "A table of the rows of a query, live. `columns` are column names of that query, in the order to show them.",
  props: z.object({
    query: z.string(),
    args,
    columns: z.array(z.string()),
  }),
});

export const LiveChart = declare({
  name: "LiveChart",
  description:
    'A bar or line chart of a query, live: one point per value of `categoryColumn`, with the count of its rows or the sum of `valueColumn` ("sum" needs it).',
  props: z.object({
    kind: z.enum(["bar", "line"]),
    query: z.string(),
    args,
    categoryColumn: z.string(),
    aggregate,
    valueColumn: z.string().optional(),
  }),
});

export const Select = declare({
  name: "Select",
  description:
    "A drop-down list bound to a $variable: choosing an option sets the variable, and every query that reads it in its args reloads.",
  props: z.object({
    label: z.string(),
    options: z.array(z.string()),
    value: reactive(z.string().optional()),
  }),
});

export const SegmentedFilter = declare({
  name: "SegmentedFilter",
  description:
    "A row of buttons bound to a $variable, for a few options: choosing one sets the variable, and every query that reads it in its args reloads.",
  props: z.object({
    label: z.string(),
    options: z.array(z.string()),
    value: reactive(z.string().optional()),
  }),
});

export const ROOT = "Screen";

/** The root: every program defines `root = Screen(...)`. `children` takes the other components. */
export const Screen = declare({
  name: ROOT,
  description: "The whole screen: a title and the components below it, in order.",
  props: z.object({
    title: z.string(),
    children: z.array(z.union([Text.ref, Stat.ref, LiveTable.ref, LiveChart.ref, Select.ref, SegmentedFilter.ref])),
  }),
});

export const COMPONENT_GROUPS = [
  { name: "Layout", components: [ROOT, "Text"] },
  { name: "Live data", components: ["Stat", "LiveTable", "LiveChart"] },
  { name: "Filters", components: ["Select", "SegmentedFilter"] },
];

/** Every definition, in the order the prompt lists them. */
export const DEFINITIONS = [Screen, Text, Stat, LiveTable, LiveChart, Select, SegmentedFilter];
