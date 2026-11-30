# Container cache fixture

The project that the container cache test builds inside a Debian container. [run.sh](../run.sh) mounts this directory
and a kizz cache into the container and runs `kizz build hello` there.
The target `hello` is not part of any build of kizz itself.

## Build hello

```starlark hello
env.inherit("PATH")
run("cc", "-o", "hello", "hello.c", expect=[0])
run("./hello", expect=[0])
```
