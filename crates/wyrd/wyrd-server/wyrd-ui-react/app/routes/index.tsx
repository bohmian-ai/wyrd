import { redirect } from 'react-router';

export function loader() {
  return redirect('/t/dev/login');
}

export default function Index() {
  return null;
}
