import { defineConfig } from 'astro/config';
import tailwindcss from '@tailwindcss/vite';

// https://astro.build/config
export default defineConfig({
  site: 'https://prax.rs',
  // Astro 7 drops a line break after inline markup by default. The pages wrap
  // prose at such places, so words would run together.
  compressHTML: true,
  vite: {
    // Without a target, Vite 8 removes the vendor prefixes older browsers need.
    build: {
      cssTarget: ['chrome111', 'edge111', 'firefox114', 'safari16.4', 'ios16.4'],
    },
    plugins: [tailwindcss()],
  },
});
