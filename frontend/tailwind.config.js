module.exports = {
  content: ["./frontend/index.html"],
  theme: {
    extend: {
      colors: {
        ink: { 950: "#0a0a0b", 900: "#101012", 800: "#16161a", 700: "#1d1d23", 600: "#26262d", 500: "#34343d" },
        line: "#2a2a31",
        text: { DEFAULT: "#e6e6ec", dim: "#9a9aa8", muted: "#6f6f7c" },
        cue: "#ff6b35",
        loop: "#3ddcbe",
        hot: "#ff4d6d",
        warn: "#ffc857",
        yt: "#ff0033",
        ytm: "#ff3344",
        sp: "#1ed760",
        sc: "#ff7700",
        bc: "#629aa9",
      },
      fontFamily: {
        display: ["Syne", "sans-serif"],
        body: ["Manrope", "sans-serif"],
        mono: ["JetBrains Mono", "ui-monospace", "monospace"],
      },
    },
  },
};
