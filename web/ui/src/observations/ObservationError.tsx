import { ErrorState, type ErrorStateProps } from '../redesign/states';
import { useObservations } from './source';

export function ObservationError(props: ErrorStateProps) {
  const { failure } = useObservations();
  return <ErrorState {...props} detail={props.error ? failure(props.error).detail : undefined} />;
}
