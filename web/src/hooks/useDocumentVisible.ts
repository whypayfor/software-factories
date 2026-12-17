import { useEffect, useState } from 'react'

function currentlyVisible(): boolean {
  if (typeof document === 'undefined') return true
  return document.visibilityState !== 'hidden'
}

export function useDocumentVisible(): boolean {
  const [visible, setVisible] = useState(currentlyVisible)

  useEffect(() => {
    const handleChange = () => setVisible(currentlyVisible())
    document.addEventListener('visibilitychange', handleChange)
    return () => document.removeEventListener('visibilitychange', handleChange)
  }, [])

  return visible
}
