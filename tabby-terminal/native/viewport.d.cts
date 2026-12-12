export interface TerminalHandle {
    input(text: string): boolean
    readViewport(buffer: Buffer): number
    resize(columns: number, rows: number): void
    scroll(lines: number): void
    historySize(): number
    close(): void
}

export interface NativeAddon {
    openTerminal(executable: string, args: string[], cwd: string, columns: number, rows: number, history: number, env?: Record<string, string>): Promise<TerminalHandle>
}

export const cellWidth: number
export const cellHeight: number
export function createViewport(host: HTMLElement, columns: number, rows: number, onRow?: (row: number, text: string) => void): {
    paint(terminal: TerminalHandle): boolean
    modes(): number
    displayOffset(): number
    destroy(): void
}
export function bindInput(host: HTMLElement, write: (text: string) => void, scroll: (lines: number) => void, options?: {
    paste?: () => void
    applicationCursor?: () => boolean
}): {
    focus(): void
    destroy(): void
}
