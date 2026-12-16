import tailwindcss from '@tailwindcss/vite'
import react from '@vitejs/plugin-react'
import { defineConfig } from 'vitest/config'
import { PRE_PAINT_SCRIPT } from './src/lib/appearance.ts'

const sfUrl = process.env.SF_URL ?? 'http://127.0.0.1:18080'

export default defineConfig({
  plugins: [
    {
      name: 'inject-appearance-prepaint',
      transformIndexHtml(html) {
        return {
          html,
          tags: [
            {
              tag: 'script',
              attrs: { 'data-appearance-prepaint': 'true' },
              children: PRE_PAINT_SCRIPT,
              injectTo: 'head-prepend',
            },
          ],
        }
      },
    },
    react(),
    tailwindcss(),
  ],
  server: {
    proxy: {
      '/v1': {
        target: sfUrl,
        changeOrigin: true,
        ws: true,
      },
    },
  },
  test: {
    environment: 'node',
    include: ['src/**/*.test.ts'],
  },
})
