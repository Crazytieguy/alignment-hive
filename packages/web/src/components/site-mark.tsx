/**
 * The favicon mark (public/favicon.svg): "Vertex Star", one comb cell with
 * its upper corner catching moonlight; keep in sync. The viewBox crops to the
 * hexagon's painted bounds (stroke half-width 2.2 beyond the vertices), so a
 * box sized to the cap height and baseline-aligned makes the hexagon span
 * exactly an "A" while the star overflows to peek above it. Render it once
 * per page: the gradient id is fixed.
 */
export function SiteMark() {
  return (
    <svg viewBox="6.8 16.48 44.4 39.04" aria-hidden="true"
      className="h-[0.6656em] w-[0.757em] shrink-0 overflow-visible"
    >
      <defs>
        <linearGradient id="ah-mark-cell" x1="0" y1="1" x2="0.35" y2="0">
          <stop offset="0" stopColor="#D89B30" />
          <stop offset="1" stopColor="#F0B44E" />
        </linearGradient>
      </defs>
      <path
        fill="none"
        stroke="url(#ah-mark-cell)"
        strokeWidth="4.4"
        strokeLinecap="round"
        strokeLinejoin="round"
        d="M44.5 28.2 L49 36 L39 53.32 L19 53.32 L9 36 L19 18.68 L25.5 18.68"
      />
      <path
        fill="#BFD2E4"
        d="M39 7.18 Q41.1 16.6 50.5 18.68 Q41.1 20.8 39 30.18 Q36.9 20.8 27.5 18.68 Q36.9 16.6 39 7.18 Z"
      />
    </svg>
  );
}
