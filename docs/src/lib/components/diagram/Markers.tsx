// Arrowheads for one SVG. Ids carry the instance prefix so diagrams on the
// same page never share a marker.
export function Markers({ id }: { id: string }) {
  return (
    <defs>
      {['data', 'control', 'ref'].map((k) => (
        <marker
          key={k}
          id={`${id}-${k}`}
          viewBox="0 0 10 10"
          refX="9"
          refY="5"
          markerWidth="7"
          markerHeight="7"
          orient="auto-start-reverse"
        >
          <path d="M0 0 L10 5 L0 10 z" className={`wd-mk-${k}`} />
        </marker>
      ))}
    </defs>
  );
}
