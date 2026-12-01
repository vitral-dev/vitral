// Terminal output. Each `vitral dev` attempt replaces the errors and warnings of the previous one:
// on a terminal the screen is cleared (like `tsc --watch`), elsewhere a separator line is printed.
// A success is one short line, so a fixed typo never leaves a stale stack on screen.

export interface Stream {
  write(text: string): unknown;
  isTTY?: boolean;
}

/** Clear the screen and the scrollback, then move to the top-left corner. */
export const CLEAR = "\x1b[2J\x1b[3J\x1b[H";

/** Longest engine error shown, so a huge message never floods the terminal. */
export const MAX_ERROR_CHARS = 8000;

export function clip(text: string, max: number = MAX_ERROR_CHARS): string {
  if (text.length <= max) return text;
  return `${text.slice(0, max)}\n… (${text.length - max} more characters)`;
}

function time(date: Date): string {
  return date.toTimeString().slice(0, 8);
}

export class Reporter {
  /** The current attempt printed an error or a warning: the next attempt replaces it. */
  private dirty = false;

  constructor(
    private readonly out: Stream,
    private readonly err: Stream,
    private readonly now: () => Date = () => new Date(),
  ) {}

  /** Before a new attempt: replace the errors and warnings of the previous one. */
  attempt(reason: string): void {
    if (this.dirty) {
      if (this.err.isTTY === true) this.err.write(CLEAR);
      else this.err.write(`--- ${time(this.now())} ${reason} ---\n`);
    }
    this.dirty = false;
  }

  info(line: string): void {
    this.out.write(`${line}\n`);
  }

  success(line: string): void {
    this.out.write(`[${time(this.now())}] ${line}\n`);
  }

  warning(line: string): void {
    this.dirty = true;
    this.err.write(`warning: ${line}\n`);
  }

  failure(block: string): void {
    this.dirty = true;
    this.err.write(`[${time(this.now())}] ${block.endsWith("\n") ? block : `${block}\n`}`);
  }
}
