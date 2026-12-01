import { expect } from "bun:test";
import { screen, waitFor } from "@testing-library/react";

/**
 * The grid once it has measured its viewport.
 *
 * react-data-grid renders its first frame at a 1×1 viewport and reads the
 * measured size through a store it subscribes to in a passive effect. When the
 * rows arrive from an adapter promise, that effect runs later, so the first
 * frame can show only the frozen columns and the first other one. A test that
 * reads or clicks a later column, or checks that no raw value is in the DOM,
 * waits for every column to be rendered first. The grids here fit the
 * 1400 px test viewport (test/happy-dom.ts), so every column renders.
 */
export async function findMeasuredGrid(name: string): Promise<HTMLElement> {
  return waitFor(() => {
    const grid = screen.getByRole("grid", { name });
    const headers = grid.querySelectorAll("[role=columnheader]").length;
    expect(headers).toBe(Number(grid.getAttribute("aria-colcount")));
    return grid;
  });
}
