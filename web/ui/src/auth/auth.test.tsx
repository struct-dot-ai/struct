import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { AuthLayout, AuthObservabilityShowcase, StructWordmark } from '.';

describe('struct-web-ui/auth', () => {
  it('draws the wordmark in the text colour, so it follows the light and dark themes', () => {
    render(<StructWordmark className="text-ink h-7" />);
    const mark = screen.getByRole('img', { name: 'Struct' });
    expect(mark).toHaveAttribute('fill', 'currentColor');
    expect(mark).toHaveClass('text-ink', 'h-7');
  });

  it('exports the showcase that the sign-in frame shows beside the form', () => {
    const { container } = render(<AuthObservabilityShowcase />);
    expect(container).toHaveTextContent('Investigate checkout 500s');
    expect(container).toHaveTextContent('checkout.validate');
  });

  it('frames a form with the wordmark, the headline and the showcase', () => {
    render(
      <AuthLayout>
        <form aria-label="Sign in" />
      </AuthLayout>
    );
    expect(screen.getByRole('img', { name: 'Struct' })).toBeInTheDocument();
    expect(screen.getByRole('heading', { name: /Stop waiting on deploys/ })).toBeInTheDocument();
    expect(screen.getByRole('form', { name: 'Sign in' })).toBeInTheDocument();
    expect(document.body).toHaveTextContent('checkout.validate');
  });
});
