import { fileURLToPath, URL } from 'node:url'

import tailwindcss from '@tailwindcss/vite'
import react from '@vitejs/plugin-react'
import { defineConfig } from 'vite'

import { normalizeAuthMode, normalizeBasePath } from './src/lib/base-path'

// The built SPA is embedded by the Rust gateway (rust-embed) at /admin/ by default,
// or built with VITE_BASE_PATH=/proxy/caio/ VITE_AUTH_MODE=proxy for an IAP gateway.
const normalizedBase = normalizeBasePath(process.env.VITE_BASE_PATH, '/admin/')
const normalizedAuthMode = normalizeAuthMode(process.env.VITE_AUTH_MODE)
const devApiPrefix = `${normalizedBase}api`

export default defineConfig({
  base: normalizedBase,
  plugins: [
    react(),
    tailwindcss(),
    {
      name: 'caio-build-metadata',
      transformIndexHtml(html) {
        return html.replace(
          '</head>',
          `  <meta name="caio-auth-mode" content="${normalizedAuthMode}" />\n  </head>`,
        )
      },
    },
  ],
  resolve: {
    alias: {
      '@': fileURLToPath(new URL('./src', import.meta.url)),
    },
  },
  server: {
    proxy: {
      // Proxy admin API calls to a locally running gateway during development.
      [devApiPrefix]: {
        target: process.env.CAIO_ADMIN_API_TARGET ?? 'http://127.0.0.1:8990',
        changeOrigin: true,
        rewrite:
          devApiPrefix === '/admin/api'
            ? undefined
            : (path) => path.replace(devApiPrefix, '/admin/api'),
      },
    },
  },
  build: {
    outDir: 'dist',
    rollupOptions: {
      output: {
        manualChunks: {
          react: ['react', 'react-dom', 'react-router-dom'],
          motion: ['framer-motion'],
          query: ['@tanstack/react-query', 'axios'],
        },
      },
    },
  },
})
