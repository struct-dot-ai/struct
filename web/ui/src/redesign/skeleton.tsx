import { cn } from '../cn';

function Skeleton({ className, ...props }: React.ComponentProps<'div'>) {
  return (
    <div
      data-slot="skeleton"
      className={cn(
        'bg-accent skin:rounded-[4px] skin:bg-fill-selected animate-pulse rounded-md',
        className
      )}
      {...props}
    />
  );
}

export { Skeleton };
