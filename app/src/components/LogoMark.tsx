import { useId } from "react";

const PRIEXO = "M24.4 9.6a3 3 0 0 1 5.2 0l20.3 37.3a3 3 0 0 1-2.6 4.4H6.7a3 3 0 0 1-2.6-4.4z";
const PRIEXO_MID = "M24.8 18.2a2.5 2.5 0 0 1 4.4 0l13.2 24.4a2.4 2.4 0 0 1-2.1 3.6H13.7a2.4 2.4 0 0 1-2.1-3.6z";
const PRIEXO_CORE = "M25.2 26.8a2 2 0 0 1 3.6 0l6.6 12.1a1.8 1.8 0 0 1-1.6 2.7H20.2a1.8 1.8 0 0 1-1.6-2.7z";
const RAYS: [string, string, string][] = [
  ["#ff82a8", "M41 31.5L61 16", "9 3.5 6 3.5 60"],
  ["#ffc266", "M41.6 32.6L62 25", "6 3.5 10 3.5 60"],
  ["#3ce4b8", "M42 34L62.2 34", "11 3.5 5 3.5 60"],
  ["#4cc8ff", "M42.2 35.4L62 43", "7 3.5 9 3.5 60"],
  ["#a888ff", "M42 36.6L61 51.5", "10 3.5 7 3.5 60"],
];

/** The PRIEXO concentric layered Liquid Glass mark. */
export function LogoMark({ size = 22, glass = "white" }: { size?: number; glass?: "white" | "indigo" }) {
  const id = useId().replace(/:/g, "");
  const beam = glass === "white" ? "#fff" : "#7c88ff";
  return (
    <svg width={size} height={size} viewBox="0 0 64 64" fill="none" aria-hidden="true" className="logo-mark">
      <defs>
        <linearGradient id={`${id}g`} x1="6" y1="8" x2="50" y2="52" gradientUnits="userSpaceOnUse">
          <stop stopColor="#8ae4ff" stopOpacity=".62" />
          <stop offset=".38" stopColor="#b89cff" stopOpacity=".46" />
          <stop offset=".72" stopColor="#ff9cd8" stopOpacity=".52" />
          <stop offset="1" stopColor="#ffd7a8" stopOpacity=".58" />
        </linearGradient>
        <linearGradient id={`${id}m`} x1="12" y1="16" x2="42" y2="48" gradientUnits="userSpaceOnUse">
          <stop stopColor="#ffffff" stopOpacity=".74" />
          <stop offset=".5" stopColor="#94e2ff" stopOpacity=".42" />
          <stop offset="1" stopColor="#f89ee2" stopOpacity=".48" />
        </linearGradient>
        <radialGradient id={`${id}c`} cx="0" cy="0" r="1" gradientUnits="userSpaceOnUse" gradientTransform="translate(27 36) rotate(90) scale(10)">
          <stop stopColor="#ffffff" stopOpacity=".95" />
          <stop offset=".55" stopColor="#a4e8ff" stopOpacity=".48" />
          <stop offset="1" stopColor="#ffffff" stopOpacity=".12" />
        </radialGradient>
        <linearGradient id={`${id}r`} x1="8" y1="8" x2="48" y2="54" gradientUnits="userSpaceOnUse">
          <stop stopColor="#ffffff" />
          <stop offset=".5" stopColor="#ffffff" stopOpacity=".58" />
          <stop offset="1" stopColor="#ffffff" stopOpacity=".92" />
        </linearGradient>
        <linearGradient id={`${id}b`} x1="1" y1="0" x2="11" y2="0" gradientUnits="userSpaceOnUse">
          <stop stopColor={beam} stopOpacity="0" />
          <stop offset="1" stopColor={beam} />
        </linearGradient>
      </defs>
      <path d="M1.5 39.5L10.6 34.7" stroke={`url(#${id}b)`} strokeWidth="3.2" strokeLinecap="round" />
      {RAYS.map(([c, d, da]) => (
        <path key={c} d={d} stroke={c} strokeWidth="3.4" strokeLinecap="round" strokeDasharray={da} />
      ))}
      <path d={PRIEXO} fill={`url(#${id}g)`} stroke={`url(#${id}r)`} strokeWidth="1.9" />
      <path d={PRIEXO_MID} fill={`url(#${id}m)`} stroke="#fff" strokeOpacity=".78" strokeWidth="1.25" />
      <path d={PRIEXO_CORE} fill={`url(#${id}c)`} stroke="#fff" strokeOpacity=".9" strokeWidth="1" />
      <circle cx="27" cy="36.5" r="2.8" fill="#fff" fillOpacity=".92" />
      <path d="M11.5 34.6L41.2 33.8" stroke="#fff" strokeOpacity=".75" strokeWidth="1.8" strokeLinecap="round" />
      <path d="M22.6 14.2L9.4 38.6" stroke="#fff" strokeOpacity=".92" strokeWidth="1.5" strokeLinecap="round" />
    </svg>
  );
}

/** Mark on the layered frosted Liquid Glass brand tile. */
export function BrandTile({ size = 28 }: { size?: number }) {
  return (
    <span className="brand-tile" style={{ width: size, height: size, borderRadius: size * 0.29 }}>
      <LogoMark size={Math.round(size * 0.78)} />
    </span>
  );
}
