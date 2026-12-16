import type { LoaderFunctionArgs, ActionFunctionArgs } from 'react-router';
import { forwardAuth } from '$lib/server/upstream';

export async function loader({ request }: LoaderFunctionArgs) {
  return forwardAuth(request, new URL(request.url));
}

export async function action({ request }: ActionFunctionArgs) {
  return forwardAuth(request, new URL(request.url));
}
