'use server';

export async function greetAction(name: string): Promise<string> {
  return `hello ${name}`;
}
