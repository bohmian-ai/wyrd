/**
 * The shared sheet of the Repository and GitHub connection components: page
 * heads, fact strips, ruled tables, state marks, banners, segmented choices
 * and notes, all from tokens. Internal; hosts place the components that use it.
 */
import type { ReactNode } from 'react';
import './RepositorySheet.css';

export default function RepositorySheet({ children }: { children: ReactNode }) {
  return <div className="wyrd-repository-sheet">{children}</div>;
}
