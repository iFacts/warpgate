export interface ResultSet {
    columns: string[]
    rows: (string | null)[][]
    truncated: boolean
}

/** A query's output in server order, like SSMS's Results and Messages tabs */
export type OutputItem =
    | { kind: 'set'; set: ResultSet }
    | { kind: 'message'; text: string; isError: boolean }

export interface QueryResult {
    items: OutputItem[]
    hadErrors: boolean
    cancelled: boolean
    elapsedMs: number
}

export type RunQuery = (sql: string) => Promise<QueryResult>

export function resultSets(result: QueryResult): ResultSet[] {
    return result.items.flatMap(i => (i.kind === 'set' ? [i.set] : []))
}

/** `[name]`, safe for any name */
export function quoteName(name: string): string {
    return `[${name.replaceAll(']', ']]')}]`
}

/** `N'text'`, safe for any text */
export function quoteString(text: string): string {
    return `N'${text.replaceAll("'", "''")}'`
}

/** Tab-separated, which pastes into Excel as cells */
export function toTsv(rows: (string | null)[][]): string {
    return rows
        .map(row =>
            row.map(v => (v ?? 'NULL').replace(/[\t\r\n]+/g, ' ')).join('\t'),
        )
        .join('\r\n')
}

export function toCsv(columns: string[], rows: (string | null)[][]): string {
    // Excel runs a cell starting with = + - @ as a formula; a leading ' keeps it
    // text. Numbers like -5 stay numbers
    const defuse = (v: string) =>
        /^[=+\-@\t\r]/.test(v) && Number.isNaN(Number(v)) ? `'${v}` : v
    const field = (v: string | null) => {
        if (v === null) {
            return ''
        }
        v = defuse(v)
        return /[",\r\n]/.test(v) ? `"${v.replaceAll('"', '""')}"` : v
    }
    return [columns, ...rows].map(row => row.map(field).join(',')).join('\r\n')
}

/** Whether a script may switch database: a `USE` outside strings, comments and [names] */
export function mayChangeDatabase(sql: string): boolean {
    const code = sql.replace(/'(?:[^']|'')*'|\[[^\]]*\]|--[^\n]*|\/\*[\s\S]*?\*\//g, ' ')
    return /(^|[\s;])use\s/i.test(code)
}

/** Calls `onMove` with the pointer's offset from where `e` started until the button is released */
export function trackDrag(
    e: PointerEvent,
    onMove: (dx: number, dy: number) => void,
): void {
    e.preventDefault()
    e.stopPropagation()
    const move = (m: PointerEvent) => onMove(m.clientX - e.clientX, m.clientY - e.clientY)
    const up = () => {
        window.removeEventListener('pointermove', move)
        window.removeEventListener('pointerup', up)
    }
    window.addEventListener('pointermove', move)
    window.addEventListener('pointerup', up)
}
