import { Nyu, NyuScene } from '@uwusuite/design';

// The installer's scenes: the package's painted Nyu (docs/nyu.md). Their height
// follows the Stage's width (App.tsx).
const art = 'mx-auto h-[min(160px,60cqw)] w-auto';

/** Nyu waits, floating, while the files are copied. */
export function WorkingScene() {
  return <Nyu pose="wartet" motion="bob" className={art} />;
}

export function GoodbyeScene() {
  return <NyuScene name="goodbye" className={art} />;
}

export function WelcomeScene() {
  return <NyuScene name="welcome" className={art} />;
}

export function DoneScene() {
  return <NyuScene name="done" motion="hop" className={art} />;
}

/** A real error shows no Nyu (docs/nyu.md). */
export function ErrorScene() {
  return null;
}

export function PuzzledScene() {
  return <NyuScene name="puzzled" className={art} />;
}
