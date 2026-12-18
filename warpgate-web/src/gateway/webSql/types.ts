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
    const field = (v: string | null) =>
        v === null ? '' : /[",\r\n]/.test(v) ? `"${v.replaceAll('"', '""')}"` : v
    return [columns, ...rows].map(row => row.map(field).join(',')).join('\r\n')
}
