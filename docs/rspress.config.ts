import * as path from 'node:path'
import { defineConfig } from '@rspress/core'
import { pluginTailwindcss } from '@rsbuild/plugin-tailwindcss'

import versions from './versions.json' with { type: 'json' }

export default defineConfig({
  root: path.join(__dirname, 'docs'),
  title: 'RMK',
  icon: '/favicon.ico',
  logo: {
    light: '/logo.svg',
    dark: '/logo.svg'
  },
  outDir: 'dist',
  sitemap: {
    siteUrl: 'https://rmk.rs'
  },
  markdown: {
    link: {
      checkAnchors: {
        // Broken anchors in the archived v0.8 and v0.7.8 docs, which live on release branches.
        excludes: [
          './keyboard_matrix.md#key-matrix',
          './2-2_local_compilation.md#_2-choose-your-hardware-and-install-the-target'
        ]
      }
    }
  },
  builderConfig: {
    plugins: [pluginTailwindcss()]
  },
  multiVersion: {
    default: versions.map((branch) => branch.split('/').pop()!)[0],
    versions: ['main', ...versions.map((branch) => branch.split('/').pop()!)]
  },
  search: {
    versioned: true
  },
  globalStyles: path.join(__dirname, 'docs/styles/index.css'),
  themeConfig: {
    llmsUI: true,
    socialLinks: [
      {
        icon: 'github',
        mode: 'link',
        content: 'https://github.com/rmk-rs/rmk'
      },
      {
        icon: 'discord',
        mode: 'link',
        content: 'https://discord.gg/HHGA7pQxkG'
      }
    ]
  }
})
