export type AuthMode = 'direct' | 'proxy'

/**
 * Validate `VITE_AUTH_MODE`. Only unset/blank (defaults to `direct`), `direct`,
 * and `proxy` are accepted; typos fail loudly instead of silently downgrading.
 */
export function normalizeAuthMode(raw: string | undefined): AuthMode {
  const trimmed = (raw ?? '').trim()
  if (!trimmed || trimmed === 'direct') {
    return 'direct'
  }
  if (trimmed === 'proxy') {
    return 'proxy'
  }
  throw new Error(`Invalid VITE_AUTH_MODE: ${JSON.stringify(raw)} (expected "direct" or "proxy")`)
}

/**
 * Normalize a configured base path into a safe in-origin absolute path prefix
 * with leading and trailing slashes (e.g. `"/admin/"`, `"/proxy/caio/"`, or `"/"`).
 * Rejects protocol-relative URLs, traversal segments, backslashes, queries,
 * fragments, encoded path separators/traversal, and internal duplicate slashes.
 */
export function normalizeBasePath(raw: string | undefined, fallback = '/admin/'): string {
  const trimmed = (raw ?? '').trim()
  if (!trimmed) {
    return fallback
  }
  if (/[?#\\]/.test(trimmed) || /\s/.test(trimmed)) {
    throw new Error(`Invalid VITE_BASE_PATH: ${JSON.stringify(raw)}`)
  }
  if (/^\/+$/.test(trimmed)) {
    return '/'
  }
  if (trimmed.startsWith('//')) {
    throw new Error(`Invalid protocol-relative VITE_BASE_PATH: ${JSON.stringify(raw)}`)
  }
  const inner = trimmed.replace(/^\/+|\/+$/g, '')
  if (!inner) {
    return '/'
  }
  const segments = inner.split('/')
  if (
    segments.some(
      (seg) =>
        !seg ||
        seg === '.' ||
        seg === '..' ||
        /%(?:2e|2f|5c)/i.test(seg),
    )
  ) {
    throw new Error(`Invalid VITE_BASE_PATH segments: ${JSON.stringify(raw)}`)
  }
  return `/${segments.join('/')}/`
}
