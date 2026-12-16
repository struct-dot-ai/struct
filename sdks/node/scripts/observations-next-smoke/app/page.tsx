import { greetAction } from '../lib/actions';
import { helpers } from '../lib/planner';
import { Counter } from './components/counter';

export const dynamic = 'force-dynamic';

export default async function Home() {
  const prefix = 'inline';
  async function inlineAction(formData: FormData): Promise<void> {
    'use server';
    void `${prefix}:${String(formData.get('name') ?? '')}`;
  }
  const greeting = await greetAction('smoke');
  return (
    <main>
      <p>score {helpers.score(1)}</p>
      <p>{greeting}</p>
      <form action={inlineAction}>
        <button type="submit">Submit</button>
      </form>
      <Counter />
    </main>
  );
}
