import { surfaceTasks } from './surface-tasks.mjs'
import { tsTasks } from './ts-tasks.mjs'
import { rgTasks } from './rg-tasks.mjs'

export const studyTasks = [...surfaceTasks, ...tsTasks, ...rgTasks]
export const repoModules = ['study-tasks', 'repositories', 'ts-tasks', 'rg-tasks']
