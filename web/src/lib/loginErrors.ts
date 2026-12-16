import { ApiError } from '../api'

export function loginErrorMessage(error: unknown): string {
  if (error instanceof ApiError) {
    switch (error.code) {
      case 'invalid_credentials':
        return 'Wrong email or password.'
      case 'too_many_attempts':
        return 'Too many attempts. Try again in a few minutes.'
      case 'network':
        return 'Could not reach the server.'
      default:
        return error.message
    }
  }
  return error instanceof Error ? error.message : 'Sign in failed.'
}
