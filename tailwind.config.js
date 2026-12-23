/** @type {import('tailwindcss').Config} */
export default {
  content: ["./index.html", "./src/**/*.{ts,tsx}"],
  theme: {
    extend: {
      colors: {
        obsidian: "#090A0D",
        graphite: "#111318",
        panel: "#171A21",
        edge: "#262A34",
        accent: "#E11D2E",
        "accent-hover": "#F42A3B",
        muted: "#8C94A6",
      },
      fontFamily: {
        sans: ["Inter", "Segoe UI", "system-ui", "sans-serif"],
        mono: ["JetBrains Mono", "Cascadia Mono", "ui-monospace", "monospace"],
      },
    },
  },
  plugins: [],
};
