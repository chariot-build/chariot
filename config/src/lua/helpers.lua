--- Create an archive source table.
--- @param url string
--- @param checksum string
--- @param kind string?
--- @return ArchiveSource
function Archive(url, checksum, kind)
    if type(url) ~= "string" then
        error("archive url must be a string")
    end

    if type(checksum) ~= "string" then
        error("archive checksum must be a string")
    end

    if kind == nil then
        local path = url:gsub("[?#].*$", ""):lower()

        if path:match("%.tar%.%w+$") or path:match("%.tgz$") or path:match("%.tar$") then
            kind = "tar"
        elseif path:match("%.zip$") then
            kind = "zip"
        else
            error("could not infer archive kind from url: " .. url)
        end
    end

    return {
        type = "archive",
        url = url,
        checksum = checksum,
        kind = kind,
    }
end

--- Create a git source table.
--- @param url string
--- @param revision string
--- @return GitSource
function Git(url, revision)
    if type(url) ~= "string" then
        error("git url must be a string")
    end

    if type(revision) ~= "string" then
        error("git revision must be a string")
    end

    return {
        type = "git",
        url = url,
        revision = revision,
    }
end

--- Create a local source table.
--- @param path string
--- @return LocalSource
function Local(path)
    if type(path) ~= "string" then
        error("local path must be a string")
    end

    return {
        type = "local",
        path = path
    }
end

local function list_helper(name, list)
    if list == nil then
        return {}
    end

    if type(list) ~= "table" then
        error(name .. " must be a table")
    end

    local count = 0
    for k, _ in pairs(list) do
        if math.type(k) ~= "integer" or k < 1 then
            error(name .. " must only contain numeric keys")
        end
        count = count + 1
    end

    for i = 1, count do
        if list[i] == nil then
            error(name .. " contains nil at index " .. i)
        end
    end

    return list
end

local function script_helper(name, value, default_network)
    if type(value) == "string" then
        return { content = value, network = default_network }
    end

    if type(value) ~= "table" then
        error(name .. " must be a string or a table")
    end

    for k, _ in pairs(value) do
        if k ~= 1 and k ~= "content" and k ~= "network" then
            error("unknown key `" .. tostring(k) .. "` in " .. name)
        end
    end

    if value[1] ~= nil and value["content"] ~= nil then
        error(name .. " content must be given either as the first element or as `content`, not both")
    end

    local content = value["content"]
    if content == nil then
        content = value[1]
    end
    if type(content) ~= "string" then
        error(name .. " content must be a string")
    end

    local network = value["network"]
    if network == nil then
        network = default_network
    elseif type(network) ~= "boolean" then
        error(name .. " network must be a boolean")
    end

    return { content = content, network = network }
end

--- Define a source and return a reference to it.
--- @param tbl { name: string, base: SourceBase, patches?: string[], prepare?: ScriptValue, dependencies?: Dependency[], env?: table<string, string | number> }
--- @return SourceRef
function Source(tbl)
    local name = tbl["name"]
    if name == nil then
        for i = 1, #tbl do
            if type(tbl[i]) == "string" then
                name = tbl[i]
                break
            end
        end
    end
    if type(name) ~= "string" then
        error("name must be a string")
    end

    local base = tbl["base"]
    if base == nil then
        for i = 1, #tbl do
            if type(tbl[i]) == "table" then
                base = tbl[i]
                break
            end
        end
    end
    if base == nil then
        error("no source base provided")
    end

    local patches = {}
    for _, patch in ipairs(list_helper("patches", tbl["patches"])) do
        table.insert(patches, chariot.read_file(patch))
    end

    local script = tbl["prepare"]
    local deps = tbl["dependencies"]
    if deps ~= nil then
        deps = list_helper("dependencies", deps)
    end
    local env = tbl["env"]

    local prepare = nil
    if script ~= nil then
        prepare = { dependencies = deps or {}, environment_variables = env or {}, script = script_helper("prepare", script, true) }
    else
        if deps ~= nil then
            warn("prepare skipped, `dependencies` is defined but `script` is not")
        end

        if env ~= nil then
            warn("prepare skipped, `env` is defined but `script` is not")
        end
    end

    return chariot.def_source(name, base, patches, prepare)
end

local function pkg_helper(platform, tbl)
    if platform ~= "target" and platform ~= "host" then
        error("wux fucked up, invalid platform `" .. platform .. "`")
    end

    local pkg = {}

    pkg["platform"] = platform

    local keytypes <const> = {
        name = { true, "string" },
        version = { true, "string" },
        revision = { platform == "target", "number" },
        env = { false, "table" },
        source = { false, "userdata" },
        dependencies = { false, "table" },
        runtime_dependencies = { false, "table" },
    }

    for key, types in pairs(keytypes) do
        if (types[1] and type(tbl[key]) ~= types[2]) and type(tbl[key]) ~= "nil" then
            error(key .. " must be a " .. types[2])
        end

        pkg[key] = tbl[key]
    end

    if pkg["revision"] == nil then
        pkg["revision"] = 1
    end

    if tbl["install"] == nil then
        error("install must be defined")
    end

    for _, key in ipairs({ "configure", "build", "install" }) do
        if tbl[key] ~= nil then
            pkg[key] = script_helper(key, tbl[key], false)
        end
    end

    pkg["environment_variables"] = {}
    if type(tbl["env"]) ~= "nil" then
        for k, v in pairs(tbl["env"]) do
            if type(k) ~= "string" then
                error("env must only contain string keys")
            end

            if type(v) ~= "string" and type(v) ~= "number" then
                error("env must only contain string or number values")
            end

            pkg["environment_variables"][k] = v
        end
    end

    pkg["dependencies"] = list_helper("dependencies", tbl["dependencies"])
    pkg["runtime_dependencies"] = list_helper("runtime_dependencies", tbl["runtime_dependencies"])

    return chariot.def_package(pkg)
end

--- Define a target package and return a reference to it.
--- @param pkg { name: string, version: string, revision: number, source: SourceRef?, dependencies?: Dependency[], runtime_dependencies?: PackageRef[], env?: table<string, string | number>, configure?: ScriptValue, build?: ScriptValue, install: ScriptValue }
function Package(pkg)
    return pkg_helper("target", pkg)
end

--- Define a host package and return a reference to it.
--- @param tool { name: string, version: string, revision: number, source: SourceRef?, dependencies?: Dependency[], runtime_dependencies?: PackageRef[], env?: table<string, string | number>, configure?: ScriptValue, build?: ScriptValue, install: ScriptValue }
function Tool(tool)
    return pkg_helper("host", tool)
end

--- Create a path object that can be joined with other paths or strings.
--- @param path string
function Path(path)
    --- @class Path
    --- @field path string
    local tbl = {
        path = path,
    }

    --- Join path with others.
    --- @param ... string|Path
    --- @return Path
    function tbl:join(...)
        path = self.path
        for _, v in ipairs({ ... }) do
            local s
            if type(v) == "string" then
                s = v
            else
                s = v.path
            end
            path = chariot.path_join(path, s)
        end
        return { path = path }
    end

    return tbl
end
