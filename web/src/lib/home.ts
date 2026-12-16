export const BIG_REQUEST_LENGTH = 400

const REPO_TOKEN = /\b[a-z0-9][a-z0-9._-]*\/[a-z0-9][a-z0-9._-]*\b/gi

const LIST_TRIGGER =
  /\b(?:across|between|services?|repos?|repositories?|apps?|packages?|projects?|microservices?)\b/gi

const IDENTIFIER = /^[a-z0-9][a-z0-9._-]*$/i

function namesSeveralItems(text: string): boolean {
  const repos = new Set(
    (text.match(REPO_TOKEN) ?? []).map((token) => token.toLowerCase()),
  )
  if (repos.size >= 2) return true

  LIST_TRIGGER.lastIndex = 0
  let match: RegExpExecArray | null
  while ((match = LIST_TRIGGER.exec(text)) !== null) {
    const start = match.index + match[0].length
    const after = text.slice(start, start + 140)
    const clause = after.split(/[.!?\n;]/)[0] ?? ''
    const items = clause
      .split(/,|\band\b|&/i)
      .map((part) => part.trim())
      .filter((part) => part.length >= 2 && IDENTIFIER.test(part))
    const distinct = new Set(items.map((item) => item.toLowerCase()))
    if (distinct.size >= 3) return true
  }
  return false
}

export function looksBigRequest(text: string): boolean {
  const trimmed = text.trim()
  if (trimmed.length > BIG_REQUEST_LENGTH) return true
  return namesSeveralItems(trimmed)
}
