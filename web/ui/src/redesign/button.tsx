import * as React from 'react';
import { Slot } from '@radix-ui/react-slot';
import { cva, type VariantProps } from 'class-variance-authority';
import { cn } from '../cn';

const buttonVariants = cva(
  "inline-flex items-center justify-center gap-2 whitespace-nowrap rounded-md text-sm font-medium transition-all disabled:pointer-events-none disabled:opacity-50 [&_svg]:pointer-events-none [&_svg:not([class*='size-'])]:size-4 shrink-0 [&_svg]:shrink-0 outline-none focus-visible:border-ring focus-visible:ring-ring/50 skin:focus-visible:ring-ring focus-visible:ring-[3px] aria-invalid:ring-destructive/20 dark:aria-invalid:ring-destructive/40 aria-invalid:border-destructive skin:text-[11px] skin:[&_svg:not([class*='size-'])]:size-3.5",
  {
    variants: {
      variant: {
        default:
          'bg-primary text-primary-foreground shadow-xs hover:bg-primary/90 skin:border skin:border-edge-control skin:bg-transparent skin:text-ink skin:shadow-none skin:hover:bg-fill-hover',
        destructive:
          'bg-destructive text-white shadow-xs hover:bg-destructive/90 focus-visible:ring-destructive/20 dark:focus-visible:ring-destructive/40 dark:bg-destructive/60 skin:border skin:border-status/40 skin:bg-transparent skin:text-status skin:shadow-none skin:hover:bg-status-tint',
        outline:
          'border bg-card shadow-xs hover:bg-accent hover:text-accent-foreground dark:bg-input/30 dark:border-input dark:hover:bg-input/50 skin:border-edge skin:bg-transparent skin:shadow-none skin:hover:bg-fill-hover skin:hover:text-ink',
        secondary:
          'bg-secondary text-secondary-foreground shadow-xs hover:bg-secondary/80 skin:bg-fill-selected skin:text-ink skin:shadow-none skin:hover:bg-edge',
        ghost:
          'hover:bg-accent hover:text-accent-foreground dark:hover:bg-accent/50 skin:hover:bg-fill-hover skin:hover:text-ink',
        link: 'text-primary underline-offset-4 hover:underline',
      },
      size: {
        default:
          'h-9 px-4 py-2 has-[>svg]:px-3 skin:h-8 skin:gap-1.5 skin:rounded-[6px] skin:px-3.5 skin:py-0 skin:has-[>svg]:px-3',
        sm: 'h-8 rounded-md gap-1.5 px-3 has-[>svg]:px-2.5 skin:h-7 skin:rounded-[6px] skin:px-2.5 skin:has-[>svg]:px-2',
        lg: 'h-10 rounded-md px-6 has-[>svg]:px-4 skin:h-8 skin:rounded-[6px] skin:px-4 skin:has-[>svg]:px-3.5',
        icon: 'size-9 skin:size-8 skin:rounded-[6px]',
      },
    },
    defaultVariants: {
      variant: 'default',
      size: 'default',
    },
  }
);

const Button = React.forwardRef<
  HTMLButtonElement,
  React.ComponentProps<'button'> &
    VariantProps<typeof buttonVariants> & {
      asChild?: boolean;
    }
>(({ className, variant, size, asChild = false, ...props }, ref) => {
  const Comp = asChild ? Slot : 'button';

  return (
    <Comp
      ref={ref}
      data-slot="button"
      className={cn(buttonVariants({ variant, size }), className)}
      {...props}
    />
  );
});
Button.displayName = 'Button';

export { Button, buttonVariants };
