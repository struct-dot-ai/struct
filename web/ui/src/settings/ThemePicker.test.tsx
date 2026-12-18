import { fireEvent, render, screen } from '@testing-library/react';
import { useTheme } from 'next-themes';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { ThemePicker } from './ThemePicker';

const setTheme = vi.hoisted(() => vi.fn());
vi.mock('next-themes', () => ({ useTheme: vi.fn() }));

describe('ThemePicker', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('offers Light, Dark and System as pictures, with the current one checked', () => {
    vi.mocked(useTheme, { partial: true }).mockReturnValue({ theme: 'dark', setTheme });
    render(<ThemePicker />);

    const choices = screen.getAllByRole('radio');
    expect(choices.map((choice) => choice.textContent)).toEqual(['Light', 'Dark', 'System']);
    expect(screen.getByRole('radio', { name: 'Dark' })).toHaveAttribute('aria-checked', 'true');
    expect(screen.getByRole('radio', { name: 'Light' })).toHaveAttribute('aria-checked', 'false');
  });

  it('sets the theme next-themes stores', () => {
    vi.mocked(useTheme, { partial: true }).mockReturnValue({ theme: 'light', setTheme });
    render(<ThemePicker />);

    fireEvent.click(screen.getByRole('radio', { name: 'System' }));
    expect(setTheme).toHaveBeenCalledWith('system');
    fireEvent.click(screen.getByRole('radio', { name: 'Dark' }));
    expect(setTheme).toHaveBeenCalledWith('dark');
  });

  it('is one tab stop, and the arrow keys move between the choices and pick them', () => {
    vi.mocked(useTheme, { partial: true }).mockReturnValue({ theme: 'dark', setTheme });
    render(<ThemePicker />);

    const [light, dark, system] = screen.getAllByRole('radio');
    expect([light, dark, system].map((choice) => choice.tabIndex)).toEqual([-1, 0, -1]);
    fireEvent.keyDown(dark, { key: 'ArrowRight' });
    expect(setTheme).toHaveBeenLastCalledWith('system');
    expect(system).toHaveFocus();
    fireEvent.keyDown(light, { key: 'ArrowLeft' });
    expect(setTheme).toHaveBeenLastCalledWith('system');
    fireEvent.keyDown(light, { key: 'ArrowDown' });
    expect(setTheme).toHaveBeenLastCalledWith('dark');
  });

  it('reads an unset theme as System', () => {
    vi.mocked(useTheme, { partial: true }).mockReturnValue({ theme: undefined, setTheme });
    render(<ThemePicker />);
    expect(screen.getByRole('radio', { name: 'System' })).toHaveAttribute('aria-checked', 'true');
  });
});
