# `sketch-bench` Design

`sketch-bench` provides a group of wrappers over sketch instance being tested.

This crate has three major functionalities:

- a `registry` that let user (through `aqpbm-cli`) knows what sketches are included, and what benchmarks are related to that sketch
- a `row` per registry entry that builds the sketch and hands it to the benchmark runtime
- a thin wrapper that ships the sketch instance to the benchmark runtime

The list of capabilities a sketch can have is also defined here (`request.rs`).

## Major Components

### Registry

The `registry` is basically a list registere sketch.

Consider "CountMin Sketch" as an example.
There are multiple library that implements "CountMin Sketch".
For each of those implementations, there can be slightly difference in terms of API and configuration.
Also, it's possible that some implementation provides some "distinct" functionalities.
In short, to use the same sketch from different library, user needs a specific way to use it (instead a common way to use all implementations).

The above exmple introduce the need of a `registry`.
`registry` contains the information of where the sketch is from:

- the algorithm name
- which library it is from
- what instance the sketch is
  - in `asap_sketchlib`, "CountMin Sketch" can depends on different data structure; it's easier to register them differently
- what "capability" this sketch is supposed to have
  - take "CountMin Sketch" as an example, common usage includes "frequency estimation" and "heavy hitters"
- which comparator scores it by default
- what operations and metrics can be supported
- which `row` builds it
- a one-line description
- whether its configuration takes a `seed` field (`takes_seed`), which `--trial-mode reseed` needs

#### Two notes for the registry

- benchmark should add minimal overhead to benchmark targets, thus compiled-time fixed setup is more favorable then runtime choice
  - it's okay to register many targets that are never tested
  - run-time dynamic dispatch (`dyn` Trait) should be avoided
- for simplicity, if a sketch instance has more than one capability to compare against, the sketch will be registered multiple time

### Row

A row is the function a registry entry points to (`row: rows::row_...`).
Rows are under [rows](../sketch-bench/src/rows/), grouped by algorithm.
A row builds the wrapper at the item type asked for, and returns one measurement per (operation, metric) asked for.
A measurement is one primed pass per run.
The row is where a sketch meets the data: it decides which column of the generated table goes into the sketch.

### Wrapper

Wrapper is the major component of `sketch-bench` crate.
Wrapper serves the functionalities about how a sketch can be used.

For example, sketch query function may take different arguments from different implementations, even for the same algorithm.
This is the wrapper's job to provide how a sketch is used.

#### Wrapper can be a closure

To achieve the functionality that a wrapper can pass a sketch around, a closure can be a good choice.
Inside the closure, how sketch is used is accomodated.
The row builds these closures, and `aqpbm-cli` passes them to `aqpbm-core` alongside the data received from `aqpbm-datagen` for benchmark result.

#### Wrapper shoud not be a trait

**Reasoning**:

A trait restricts the input of a function to be the same across different implementation.
However, it's natural that different sketch functions have different input.
It can be inferred that the function needs certain operations to process the common input to a format that the sketch can take.
The process of common input is an overhead that cannot be avoided.
In time-related benchmark, this is bad.
Thus, a wrapper should not be a trait.

### Parameters

[params.rs](../sketch-bench/src/params.rs) defines the construction parameters, one struct per algorithm.
Each struct implements `SketchParams`: `ALGORITHM` names the algorithm, and `canonical()` gives one configuration that builds.
All libraries of one algorithm share its struct.
`--config 'k1=v1 k2=v2'` is parsed into a `ParamSet` (`ParamSet::single`), and a wrapper reads it back as the algorithm's struct (`ParamSet::parse`).
An unknown key is an error that names the key.

## Input

Requirement that `aqpbm-cli` received from command line.
The requirement is passed as a `Requirement` struct (`request.rs`) that contains the following:

- variant name
- library (the library that contains this implementation)
- configuration and parameters, already parsed
- item type to build the sketch at
- worker threads, for the parallel-insert sketches (`*-parallel`)
- merge shards and how the stream is split, for `merge`
- group columns, for `hydra-*` sketches
- comparator and quantile fractions, for accuracy
- where to write per-group errors (`per_group_out`), for `hydra-*` sketches
- runs, warm-up runs, and the trial index if any

The operations and metrics to benchmark are passed next to it.
Not all metrics and operations are supported by all sketch.
For example, `prepare` as an operation exists for `kll-cumulative-distribution` and the `polars` exact baselines but missing for most sketches.
The `registry` describes available metrics, operations and capabilities of each sketch instance with `OperationMask`, `MetricsMask` and `Capability`.

## Output

`registry::check` returns an error message if the requirement does not fit the sketch.
Error message will states what is failed.
Otherwise the row returns one measurement per (operation, metric), each one primed pass per run, ready for `aqpbm-core` to time.

## Open questions

- **How wide the compiled-in matrix table should be.** A CMS row whose shape is baked at compile time runs only at the shapes some build instantiated.
  The table therefore decides what is measurable without recompiling.
  Widening it is nearly free in compile time but costs rlib size.
  The ceiling comes from an unoptimised build materialising the largest array on a test thread's stack, so it is a property of the build alone.

- **Whether the exact baselines should take a config at all.** They compute the exact answer, so no value changes what they return, and they parse the config only to refuse what their siblings refuse.
  Accepting anything would let a config that fails on every sketch row still produce a baseline number.
