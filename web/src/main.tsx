import '@fontsource-variable/geist'
import '@fontsource-variable/geist-mono'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { RouterProvider } from '@tanstack/react-router'
import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { AppearanceProvider } from './appearance'
import { AuthProvider } from './auth'
import './index.css'
import { isDesktop } from './lib/desktop'
import { stepZoom, zoomKeyAction } from './lib/zoom'
import { router } from './router'

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      retry: false,
    },
  },
})

if (isDesktop()) {
  window.addEventListener(
    'keydown',
    (event) => {
      const action = zoomKeyAction(event)
      if (action === null) return
      event.preventDefault()
      event.stopPropagation()
      void stepZoom(action)
    },
    { capture: true },
  )
}

const container = document.getElementById('root')
if (!container) {
  throw new Error('root element is missing')
}

createRoot(container).render(
  <StrictMode>
    <QueryClientProvider client={queryClient}>
      <AppearanceProvider>
        <AuthProvider>
          <RouterProvider router={router} />
        </AuthProvider>
      </AppearanceProvider>
    </QueryClientProvider>
  </StrictMode>,
)
