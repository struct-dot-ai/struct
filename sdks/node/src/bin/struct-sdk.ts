#!/usr/bin/env node
import { runCli } from '../observations/post-build-cli.js';

process.exitCode = runCli(process.argv.slice(2));
