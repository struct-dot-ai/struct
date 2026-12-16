import { register, supportsSyncHooks } from 'import-in-the-middle/register-hooks.mjs';

export { supportsSyncHooks };
export const registerImportHook: typeof register | undefined = register;
