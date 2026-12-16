import { Dither } from '../components/Dither'

interface ComingSoonPageProps {
  title: string
  description: string
}

export function ComingSoonPage({ title, description }: ComingSoonPageProps) {
  return (
    <div className="relative overflow-hidden rounded-[6px] border border-line bg-panel">
      <Dither kind="hero" className="absolute inset-0 h-full w-full opacity-70" />
      <div className="relative px-6 py-10">
        <div className="label-mono">Coming soon</div>
        <h1 className="mt-2 text-2xl font-medium tracking-[-0.04em]">
          {title}
        </h1>
        <p className="mt-2 max-w-md text-[12px] text-mut">{description}</p>
      </div>
    </div>
  )
}
