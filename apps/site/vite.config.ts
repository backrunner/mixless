import adapter from '@sveltejs/adapter-static';
import { vitePreprocess } from '@sveltejs/vite-plugin-svelte';
import { svedocsPreprocess, svedocsSvelteExtensions } from 'svedocs/svelte';

import tailwindcss from '@tailwindcss/vite';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vite';
import { svedocs } from 'svedocs/vite';
import config from './svedocs.config.ts';

export default defineConfig({
  plugins: [
    svedocs({ config, theme: { components: {
      Navbar: '#lib/theme/Navbar.svelte',
      Footer: '#lib/theme/Footer.svelte'
    } } }),
    tailwindcss(),
    sveltekit({
      adapter: adapter({ fallback: '404.html' }),
      extensions: [...svedocsSvelteExtensions],
      preprocess: [vitePreprocess(), svedocsPreprocess()],
      paths: { origin: config.site?.url, relative: false },
      prerender: {
        handleHttpError: ({ path, message }) => {
          // The download resolver runs in worker.mjs.
          if (path === '/download' || path === '/download/') return;
          throw new Error(message);
        }
      }
    })
  ]
});
